//! `task:cancel` closes the task's pull request only once the task's work is safe (`task/cancel`), and a task pull request
//! closed without a merge cancels its task (`task/publish-and-merge`), against the wake tests' fake Host and merge queue:
//! commits nobody published are kept as a recovery bundle first; any other unsaved work, a failed export and GitHub that
//! cannot be reached leave the pull request open and the Instance in place; a merge that wins the race is recorded and
//! ends the task as merged; a pending safety wake owns the end.

use orbit_extension::task_merge::{MergedPullRequest, PullRequestState};

use super::*;
use crate::teardown;

fn calls_of(fake: &Fake, step: &str) -> usize {
    fake.calls().iter().filter(|call| **call == step).count()
}

async fn queue() -> Arc<MergeQueue> {
    laravel::container::resolve::<MergeQueue>()
        .await
        .unwrap()
        .into()
}

/// A published task waiting for review on open pull request 7, with its task instance `power` and a start attempt that
/// still owns it.
async fn waiting(power: &'static str) -> (i64, Arc<Fake>) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::sql("UPDATE task_instances SET active_owner = 'start-1' WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    (group.id, fake(power).await)
}

async fn status(task: i64) -> TaskStatus {
    tasks::status_of(&tasks::find(task).await.unwrap()).unwrap()
}

/// The task is open with its task instance and its start attempt, and nothing was read or removed on the node.
async fn untouched(fake: &Fake, task: i64) {
    assert_eq!(status(task).await, TaskStatus::WaitingForReview);
    let owner = tasks_store::sql("SELECT active_owner FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten();
    assert_eq!(owner.as_deref(), Some("start-1"));
    assert_eq!(
        tasks_store::task_instance(task)
            .await
            .unwrap()
            .and_then(|binding| binding.instance_id),
        Some(INSTANCE)
    );
    for step in ["task_work", "task_history", "instance_destroy"] {
        assert_eq!(calls_of(fake, step), 0, "{step}: {:?}", fake.calls());
    }
}

/// A commit the task never published.
const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// `task:cancel` without its Operation: one attempt, as [`lifecycle::end`] runs it.
async fn cancel(fake: &Arc<Fake>, task: i64) -> HostResult<()> {
    lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
}

/// An explicit `task:cancel` request, settled with its Operations; answers the last cancel's result.
async fn requested(fake: &Arc<Fake>, task: i64, body: &[u8]) -> Value {
    lifecycle::end(
        fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::EndInput::parse(body).unwrap(),
    )
    .await
    .unwrap();
    // The safety wake starts in the background, so its Operation may come only after the cancel's.
    for _ in 0..3 {
        settle(fake).await;
        wake::settled_claims().await;
    }
    let last = fake
        .operation_inputs()
        .into_iter()
        .rfind(|(_, kind, _)| kind == lifecycle::CANCEL)
        .unwrap()
        .0;
    fake.outputs
        .lock()
        .unwrap()
        .get(&last)
        .cloned()
        .unwrap_or_default()
}

async fn settle(fake: &Fake) {
    for (id, ..) in fake.operation_inputs() {
        fake.settle(id).await;
    }
}

/// The task checkout as Conn Server reports it, clean on its task branch at `head` with three commits never published.
fn unpublished(head: &str) -> orbit_proto::conn::Work {
    checkout(&|work| work["headCommit"] = json!(head))
}

/// [`unpublished`] with `change` made to it.
fn checkout(change: &dyn Fn(&mut Value)) -> orbit_proto::conn::Work {
    let mut row = checkout_row(orbit_proto::INSTANCE_WORKSPACE, &[], 3, 0);
    row["work"]["headCommit"] = json!(OTHER);
    row["work"]["unpushed"]["branches"] = json!([{"name": NAME, "count": 3}]);
    change(&mut row["work"]);
    conn_server_work("dirty", &[row])
}

/// The commits kept for the task, newest first.
async fn heads(task: i64) -> Vec<String> {
    let kept = crate::recovery::list(task).await.unwrap();
    kept.into_iter().map(|bundle| bundle.head_commit).collect()
}

/// The cancel is held: the pull request was never closed, and the task keeps its Instance and says why.
async fn held_open(fake: &Fake, task: i64, needle: &str) {
    assert!(
        queue().await.closed.lock().unwrap().is_empty(),
        "{needle}: the pull request stays open"
    );
    assert_eq!(calls_of(fake, "instance_destroy"), 0, "{needle}");
    assert_eq!(status(task).await, TaskStatus::WaitingForReview);
    let shown = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(shown.reason, AttentionReason::UnsavedWork);
    let message = shown.message.unwrap();
    assert!(message.contains(needle), "{needle:?} in {message}");
    assert!(
        message.contains("task:cancel") && message.contains("force: true"),
        "{message}"
    );
    assert!(
        !message.contains("or push") && !message.contains("push the"),
        "no agent can push: {message}"
    );
}

fn merged_into(base: &str) -> PullRequestState {
    PullRequestState::Merged(MergedPullRequest {
        base_branch: base.into(),
        head: Some(commit(HEAD)),
        merged_at: Utc::now(),
        merge_commit_sha: Some(BASE.into()),
    })
}

async fn merged_at(task: i64) -> Option<DateTime<Utc>> {
    tasks::find(task).await.unwrap().merged_at
}

/// Waits until a background reaction started an Operation of `kind`, and settles every running Operation.
async fn started(fake: &Fake, kind: &str) {
    for _ in 0..400 {
        if fake
            .operation_inputs()
            .iter()
            .any(|(_, started, _)| started == kind)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    woken(fake).await;
}

fn operations_of(fake: &Fake, kind: &str) -> usize {
    fake.operation_inputs()
        .iter()
        .filter(|(_, started, _)| started == kind)
        .count()
}

#[laravel::test(app = app)]
async fn task_cancel_closes_the_pull_request_only_after_the_work_is_safe(_app: Application) {
    let (task, fake) = waiting("awake").await;
    lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    let closed = queue().await.closed.lock().unwrap().clone();
    assert_eq!(closed.len(), 1);
    let (number, before) = &closed[0];
    assert_eq!(*number, 7);
    assert!(before.contains(&"task_work"), "{before:?}");
    assert!(!before.contains(&"instance_destroy"), "{before:?}");
    // The checkout is read again between the close and the removal.
    let calls = fake.calls();
    let after = &calls[before.len()..];
    let read = after.iter().position(|step| *step == "task_work");
    let removed = after.iter().position(|step| *step == "instance_destroy");
    assert!(read.is_some() && read < removed, "{after:?}");
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    assert!(tasks_store::task_instance(task).await.unwrap().is_none());

    // A repeated cancel finds the task ended and asks GitHub nothing.
    lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    assert_eq!(queue().await.closed.lock().unwrap().len(), 1);
}

#[laravel::test(app = app)]
async fn a_pull_request_github_cannot_read_now_leaves_the_task_as_it_was(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *queue().await.cancellable.lock().unwrap() = Some(Err(crate::conflict::github_unavailable()));
    // With and without force: GitHub is never skipped.
    for check in [teardown::Check::Work, teardown::Check::Skip] {
        let refused = lifecycle::close(&fake.host(), task, lifecycle::End::Cancel, check)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "github.unavailable");
        untouched(&fake, task).await;
    }
    assert!(queue().await.closed.lock().unwrap().is_empty());
}

/// GitHub answers the first read and is gone when the pull request should close.
#[laravel::test(app = app)]
async fn an_outage_when_the_pull_request_closes_keeps_the_instance_and_a_repeat_ends_the_task(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    *queue().await.close.lock().unwrap() = Some(Err(crate::conflict::github_unavailable()));
    for check in [teardown::Check::Work, teardown::Check::Skip] {
        let refused = lifecycle::close(&fake.host(), task, lifecycle::End::Cancel, check)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "github.unavailable");
        assert_eq!(calls_of(&fake, "instance_destroy"), 0);
        assert_eq!(status(task).await, TaskStatus::WaitingForReview);
    }
    // What was kept before the outage serves the repeated cancel.
    assert_eq!(heads(task).await, [OTHER]);
    *queue().await.close.lock().unwrap() = None;
    cancel(&fake, task).await.unwrap();
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

#[laravel::test(app = app)]
async fn a_merge_that_wins_the_race_with_task_cancel_ends_a_waiting_task_as_merged(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    // Open at the first read, merged when it should close.
    *queue().await.close.lock().unwrap() = Some(Ok(merged_into("main")));
    let refused = cancel(&fake, task).await.unwrap_err();
    assert_eq!(refused.code, "tasks.not_cancellable");
    assert!(merged_at(task).await.is_some());
    // The cancel removed nothing; the merge's own end does, as `tasks.complete`.
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);
    started(&fake, crate::merged::KIND).await;
    assert_eq!(status(task).await, TaskStatus::Completed);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
}

#[laravel::test(app = app)]
async fn a_merge_found_before_task_cancel_changes_anything_ends_the_task_as_merged(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    *queue().await.cancellable.lock().unwrap() = Some(Ok(merged_into("main")));
    let refused = cancel(&fake, task).await.unwrap_err();
    assert_eq!(refused.code, "tasks.not_cancellable");
    untouched(&fake, task).await;
    assert!(queue().await.closed.lock().unwrap().is_empty());
    started(&fake, crate::merged::KIND).await;
    assert_eq!(status(task).await, TaskStatus::Completed);
}

#[laravel::test(app = app)]
async fn a_merge_that_wins_the_race_with_task_cancel_is_held_on_a_task_still_at_work(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    store::progress(task, TaskStatus::Running).await.unwrap();
    // Merged at another head than the publication: the running agents are not stopped.
    *queue().await.close.lock().unwrap() = Some(Ok(PullRequestState::Merged(MergedPullRequest {
        base_branch: "main".into(),
        head: Some(commit(BASE)),
        merged_at: Utc::now(),
        merge_commit_sha: None,
    })));
    let refused = lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "tasks.not_cancellable");
    assert!(merged_at(task).await.is_some());
    let mut flagged = None;
    for _ in 0..400 {
        flagged = attention(&tasks::find(task).await.unwrap());
        if flagged.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(flagged, Some(AttentionReason::PullRequestMerged));
    assert_eq!(status(task).await, TaskStatus::Running);
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);
}

#[laravel::test(app = app)]
async fn a_merge_into_another_branch_does_not_stop_task_cancel(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *queue().await.close.lock().unwrap() = Some(Ok(merged_into("release")));
    lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    assert!(merged_at(task).await.is_none());
}

#[laravel::test(app = app)]
async fn a_task_pull_request_closed_unmerged_cancels_its_task_once(_app: Application) {
    use orbit_extension::Extension as _;

    let (task, fake) = waiting("awake").await;
    // A standalone pull request matches no task.
    assert_eq!(crate::merged::closed_unmerged(1, 99).await.unwrap(), 0);

    // Reopened before the live read: nothing changes.
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::Open));
    assert_eq!(crate::merged::closed_unmerged(1, 7).await.unwrap(), 1);
    crate::Tasks.background_settled().await;
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 0);
    assert_eq!(status(task).await, TaskStatus::WaitingForReview);

    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    assert_eq!(crate::merged::closed_unmerged(1, 7).await.unwrap(), 1);
    crate::Tasks.background_settled().await;
    settle(&fake).await;
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    // The unsaved-work check ran before the close and again before the removal.
    assert_eq!(calls_of(&fake, "task_work"), 2);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    assert!(tasks_store::task_instance(task).await.unwrap().is_none());

    // A repeated delivery matches the ended task no more.
    assert_eq!(crate::merged::closed_unmerged(1, 7).await.unwrap(), 0);
    crate::merged::after_close(fake.host(), task).await.unwrap();
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 1);
}

#[laravel::test(app = app)]
async fn a_pull_request_closed_unmerged_leaves_a_merged_task_to_its_merge(_app: Application) {
    let (task, fake) = waiting("awake").await;
    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    assert_eq!(crate::merged::closed_unmerged(1, 7).await.unwrap(), 0);
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    crate::merged::after_close(fake.host(), task).await.unwrap();
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 0);
}

#[laravel::test(app = app)]
async fn a_pull_request_closed_unmerged_waits_for_the_safety_wake_of_a_running_cancel(
    _app: Application,
) {
    let (task, fake) = waiting("asleep").await;
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    // The cancel waits for its safety wake, which the node holds, and someone closes the pull request meanwhile.
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let refused = lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, teardown::WAKING);
    assert_eq!(
        tasks_store::teardown(task).await.unwrap().as_deref(),
        Some("cancel")
    );

    // The closed webhook that follows leaves the pending end to its wake.
    crate::merged::after_close(fake.host(), task).await.unwrap();
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 0);

    *fake.gate.lock().unwrap() = None;
    gate.notify_one();
    woken(&fake).await;
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
}

#[laravel::test(app = app)]
async fn late_github_feedback_after_task_cancel_is_ignored(_app: Application) {
    let (task, fake) = waiting("awake").await;
    lifecycle::close(
        &fake.host(),
        task,
        lifecycle::End::Cancel,
        teardown::Check::Work,
    )
    .await
    .unwrap();
    assert!(!admits_feedback(task, &feedback()).await.unwrap());
    assert_eq!(
        record_feedback(task, feedback()).await.unwrap(),
        FeedbackAdmission::Ignored
    );
    let checks = GitHubFeedback {
        source: FeedbackSource::Checks(commit(HEAD)),
        ..feedback()
    };
    assert_eq!(
        record_feedback(task, checks).await.unwrap(),
        FeedbackAdmission::Ignored
    );
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    assert!(fake.calls().iter().all(|step| *step != "task_turn"));
}

// ---- the work comes first ----

#[laravel::test(app = app)]
async fn task_cancel_keeps_unpublished_commits_before_it_closes_the_pull_request(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    let result = requested(&fake, task, b"").await;
    assert_eq!(status(task).await, TaskStatus::Cancelled);

    let (_, before) = queue().await.closed.lock().unwrap()[0].clone();
    assert!(before.contains(&"preserve_task_branch"), "{before:?}");
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    // Kept, never pushed: nothing of a cancelled task reaches its branch.
    assert_eq!(calls_of(&fake, "push_task_branch"), 0);

    // The Operation names the bundle and how to get it back.
    let kept = &result["recovery_bundles"][0];
    assert_eq!(kept["task_id"], task);
    assert_eq!(kept["head_commit"], OTHER);
    assert_eq!(kept["base_commit"], BASE);
    assert_eq!(kept["base_branch"], "main");
    assert_eq!(kept["branch"], NAME);
    assert_eq!(
        kept["download"],
        format!("/api/v1/tasks/{task}/recovery-bundle?commit={OTHER}")
    );
    let restore = kept["restore"].as_str().unwrap();
    assert!(
        restore.contains("git fetch ./task-")
            && restore.contains("https://github.com/acme/shop.git"),
        "{restore}"
    );
    let bundle = format!("bundle of {OTHER}");
    assert_eq!(kept["size_bytes"], bundle.len());

    // A repeated cancel finds the task ended, keeps the bundle and exports nothing again.
    let again = requested(&fake, task, b"").await;
    assert_eq!(again["recovery_bundles"], result["recovery_bundles"]);
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 1);
}

#[laravel::test(app = app)]
async fn a_task_that_never_published_keeps_its_commits_and_is_cancelled(_app: Application) {
    let (task, fake) = waiting("awake").await;
    tasks_store::sql("DELETE FROM task_publications WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    cancel(&fake, task).await.unwrap();
    assert_eq!(heads(task).await, [OTHER]);
    assert!(queue().await.closed.lock().unwrap().is_empty());
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

/// Work a bundle of the task branch would not hold keeps everything, the pull request too.
#[laravel::test(app = app)]
async fn work_that_is_not_only_commits_on_the_task_branch_keeps_the_pull_request_open(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    let cases: Vec<(HostResult<orbit_proto::conn::Work>, &str)> = vec![
        (
            Ok(checkout(&|work| {
                work["uncommitted"]["files"] = json!(1);
                work["uncommitted"]["paths"] = json!(["wip.rs"]);
            })),
            "wip.rs",
        ),
        (
            Ok(checkout(&|work| work["stashes"] = json!(1))),
            "1 stash(es)",
        ),
        (
            Ok(checkout(&|work| {
                work["unpushed"]["count"] = json!(5);
                work["unpushed"]["branches"] =
                    json!([{"name": NAME, "count": 3}, {"name": "spike", "count": 2}]);
            })),
            "commits that are not on the task branch",
        ),
        (
            Ok(checkout(&|work| work["branch"] = json!("spike"))),
            "is on branch \"spike\", not on the task branch",
        ),
        (
            Ok(checkout(&|work| work["branch"] = Value::Null)),
            "is on no branch (detached HEAD)",
        ),
        (
            Ok(checkout(&|work| work["state"] = json!("conflicted"))),
            "unresolved merge conflicts",
        ),
        (
            Ok(checkout(&|work| work["state"] = json!("unknown"))),
            "an unknown work state",
        ),
        (
            Ok(conn_server_work("clean", &[])),
            "did not report the task checkout",
        ),
        (
            Err(Refusal::new(502, "conn.work_failed", "Conn timed out.")),
            "could not be read, so it is unknown (Conn timed out)",
        ),
    ];
    for (reply, needle) in cases {
        *fake.work_reply.lock().unwrap() = Some(reply);
        let refused = cancel(&fake, task).await.unwrap_err();
        assert_eq!(refused.code, teardown::HELD, "{needle}");
        held_open(&fake, task, needle).await;
    }
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 0);
    assert_eq!(heads(task).await, Vec::<String>::new());
}

#[laravel::test(app = app)]
async fn a_failed_export_keeps_the_pull_request_open_and_the_instance(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    for (code, message) in [
        ("tasks.bundle_failed", "The bundle is larger than 16 MiB."),
        ("tasks.recovery_unproven", "The branch does not restore."),
        ("node.offline", "Node dev is offline."),
    ] {
        *fake.preserve_refusal.lock().unwrap() = Some(Refusal::conflict(code, message));
        let refused = cancel(&fake, task).await.unwrap_err();
        assert_eq!(refused.code, teardown::HELD);
        held_open(&fake, task, message.trim_end_matches('.')).await;
        assert_eq!(heads(task).await, Vec::<String>::new(), "nothing half-kept");
    }
    // Once the export works, the same request ends the task.
    *fake.preserve_refusal.lock().unwrap() = None;
    cancel(&fake, task).await.unwrap();
    assert_eq!(heads(task).await, [OTHER]);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

/// The agents still run while a cancel exports: what they commit meanwhile is kept too, and what they leave uncommitted
/// holds the cancel.
#[laravel::test(app = app)]
async fn work_that_changes_during_the_export_is_read_again(_app: Application) {
    let (task, fake) = waiting("awake").await;
    let later = "9".repeat(40);
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    fake.work_after_export.lock().unwrap().extend([
        unpublished(&later),
        checkout(&|work| {
            work["headCommit"] = json!("9".repeat(40));
            work["uncommitted"]["files"] = json!(1);
            work["uncommitted"]["paths"] = json!(["late.rs"]);
        }),
    ]);
    let refused = cancel(&fake, task).await.unwrap_err();
    assert_eq!(refused.code, teardown::HELD);
    held_open(&fake, task, "late.rs").await;
    assert_eq!(heads(task).await, [later.as_str(), OTHER]);

    // A checkout that never settles is given up on, not removed.
    let moving = |digit: &str| unpublished(&digit.repeat(40));
    *fake.work_reply.lock().unwrap() = Some(Ok(moving("1")));
    fake.work_after_export
        .lock()
        .unwrap()
        .extend(["2", "3", "4"].map(moving));
    let refused = cancel(&fake, task).await.unwrap_err();
    assert_eq!(refused.code, teardown::HELD);
    held_open(&fake, task, "kept changing").await;
}

/// GitHub took its time to close the pull request, and an agent committed meanwhile.
#[laravel::test(app = app)]
async fn a_commit_made_while_the_pull_request_closes_is_kept_before_the_removal(_app: Application) {
    let (task, fake) = waiting("awake").await;
    let reply = Arc::clone(&fake);
    *queue().await.during_close.lock().unwrap() = Some(Box::new(move || {
        *reply.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    }));
    cancel(&fake, task).await.unwrap();
    assert_eq!(heads(task).await, [OTHER]);
    let calls = fake.calls();
    let kept = calls
        .iter()
        .position(|step| *step == "preserve_task_branch");
    let removed = calls.iter().position(|step| *step == "instance_destroy");
    assert!(kept.is_some() && kept < removed, "{calls:?}");
}

// ---- one safety wake per request ----

/// Task 1290 in production: its one safety wake was spent, it slept again, and no later cancel could ever read it.
#[laravel::test(app = app)]
async fn a_task_that_sleeps_again_after_a_spent_wake_can_still_be_cancelled(_app: Application) {
    let (task, fake) = waiting("asleep").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(checkout(&|work| work["stashes"] = json!(1))));
    requested(&fake, task, b"").await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    held_open(&fake, task, "1 stash(es)").await;

    // The work was put right, and the Instance slept again.
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    *fake.power.lock().unwrap() = "asleep";
    let result = requested(&fake, task, b"").await;
    assert_eq!(calls_of(&fake, "instance_wake"), 2);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    // The cancel that the wake resumed names what it kept.
    assert_eq!(result["recovery_bundles"][0]["head_commit"], OTHER);
}

/// One attempt never wakes twice: an Instance that sleeps again at once holds it instead of looping.
#[laravel::test(app = app)]
async fn one_cancellation_attempt_wakes_the_instance_once(_app: Application) {
    let (task, fake) = waiting("asleep").await;
    *fake.wake_error.lock().unwrap() = Some("The node is offline".into());
    requested(&fake, task, b"").await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    held_open(&fake, task, "The node is offline").await;
    // Whatever runs by itself repeats the end without a new attempt, and so without a wake.
    *fake.power.lock().unwrap() = "asleep";
    let refused = cancel(&fake, task).await.unwrap_err();
    assert_eq!(refused.code, teardown::HELD);
    wake::settled_claims().await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
}

#[laravel::test(app = app)]
async fn requests_that_repeat_a_waking_cancel_share_its_wake(_app: Application) {
    let (task, fake) = waiting("asleep").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    for _ in 0..3 {
        tasks_store::open_cancel_attempt(task).await.unwrap();
        let refused = cancel(&fake, task).await.unwrap_err();
        assert_eq!(refused.code, teardown::WAKING);
    }
    assert_eq!(
        tasks_store::teardown(task).await.unwrap().as_deref(),
        Some("cancel")
    );
    *fake.gate.lock().unwrap() = None;
    gate.notify_one();
    woken(&fake).await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

// ---- nothing repeats a held cancel by itself ----

#[laravel::test(app = app)]
async fn a_closed_pull_request_does_not_repeat_a_cancel_held_for_unsaved_work(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(checkout(&|work| work["stashes"] = json!(1))));
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    // The webhook starts the one cancel; each later reconciliation finds the same closed pull request.
    for _ in 0..4 {
        crate::merged::after_close(fake.host(), task).await.unwrap();
        settle(&fake).await;
    }
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);

    // A person may still ask.
    *fake.work_reply.lock().unwrap() = None;
    requested(&fake, task, b"").await;
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

/// An implementer's handoff left `unsaved_work`, and no end looked at it yet: the closed pull request still cancels once.
#[laravel::test(app = app)]
async fn a_closed_pull_request_still_cancels_a_task_its_handoff_flagged(_app: Application) {
    let (task, fake) = waiting("awake").await;
    let message = "The handoff left work.";
    // The agent holds the flag of a handoff; an end flags only the task.
    let flagged = tasks_store::sql(
        "UPDATE task_agents SET attention_reason = 'unsaved_work', attention_message = ?2 WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(message)
    .update()
    .await
    .unwrap();
    assert!(flagged > 0);
    tasks_store::flag(
        task,
        AttentionReason::UnsavedWork,
        Some(message),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(handoff_holds_work(task).await.unwrap());
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    crate::merged::after_close(fake.host(), task).await.unwrap();
    settle(&fake).await;
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

/// The Hub restarted after it closed the pull request and before it removed the Instance: the reconciliation of the
/// closed pull request finishes the cancel with what was kept, and never exports it again.
#[laravel::test(app = app)]
async fn a_cancel_cut_off_after_the_close_is_finished_by_the_next_reconciliation(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    *fake.destroy_refusal.lock().unwrap() =
        Some(Refusal::new(503, "node.unavailable", "The Hub stopped."));
    cancel(&fake, task).await.unwrap_err();
    assert_eq!(queue().await.closed.lock().unwrap().len(), 1);
    assert_eq!(status(task).await, TaskStatus::WaitingForReview);

    *fake.destroy_refusal.lock().unwrap() = None;
    let closed = Some(Ok(PullRequestState::ClosedUnmerged));
    queue().await.state.lock().unwrap().clone_from(&closed);
    queue()
        .await
        .cancellable
        .lock()
        .unwrap()
        .clone_from(&closed);
    crate::merged::after_close(fake.host(), task).await.unwrap();
    settle(&fake).await;
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 1);
    assert_eq!(heads(task).await, [OTHER]);
}

#[laravel::test(app = app)]
async fn a_forced_cancel_reads_and_keeps_nothing_and_still_closes_the_pull_request(
    _app: Application,
) {
    let (task, fake) = waiting("asleep").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    let result = requested(&fake, task, br#"{"force": true}"#).await;
    assert_eq!(result["warning"], teardown::FORCED);
    assert!(result.get("recovery_bundles").is_none(), "{result}");
    for step in ["task_work", "preserve_task_branch", "instance_wake"] {
        assert_eq!(calls_of(&fake, step), 0, "{step}");
    }
    assert_eq!(queue().await.closed.lock().unwrap().len(), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

/// A stored bundle that is no longer what Orbit verified is never taken for a safe copy, and the reconciliation of the
/// closed pull request does not find that out again and again.
#[laravel::test(app = app)]
async fn a_damaged_bundle_holds_the_cancel_under_its_own_code_and_nothing_repeats_it(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    crate::recovery::preserve(&*fake, task, INSTANCE, &commit(OTHER))
        .await
        .unwrap();
    tasks_store::sql("UPDATE task_recovery_bundles SET bundle = x'00' WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    for _ in 0..3 {
        crate::merged::after_close(fake.host(), task).await.unwrap();
        settle(&fake).await;
    }
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 1);
    held_open(&fake, task, "is not the one Orbit verified").await;

    // A person who asks is told the same, by the code that names the damage.
    let refused = cancel(&fake, task).await.unwrap_err();
    assert_eq!(refused.code, "tasks.recovery_damaged");
    assert_eq!(refused.status, 500);
    assert!(
        refused.message.contains("Copy the commits out"),
        "{refused:?}"
    );
    held_open(&fake, task, "is not the one Orbit verified").await;
}

// ---- what a refused or interrupted cancel leaves behind ----

/// Whether the task still has an automatic retry of its publication, and whether its cancel's safety wake is spent.
async fn allowances(task: i64) -> (bool, bool) {
    let retry = crate::retries::get(task, crate::retries::RetryKind::Publish)
        .await
        .unwrap();
    let spent = tasks_store::sql(
        "SELECT safety_wake_cancel_at IS NOT NULL FROM task_instances WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .scalar::<bool>()
    .await
    .unwrap()
    .unwrap();
    (retry.is_some(), spent)
}

/// GitHub could not answer an explicit cancel: the task keeps the retry that brings it on without a person.
#[laravel::test(app = app)]
async fn a_requested_cancel_replaces_retries_and_the_spent_wake_only_once_github_answered(
    _app: Application,
) {
    let (task, fake) = waiting("asleep").await;
    crate::retries::record(
        task,
        crate::retries::RetryKind::Publish,
        "GitHub is down.",
        None,
    )
    .await
    .unwrap();
    assert!(
        tasks_store::request_safety_wake(task, "cancel", Utc::now())
            .await
            .unwrap()
    );
    tasks_store::clear_wake(task).await.unwrap();
    tasks_store::clear_teardown(task).await.unwrap();
    assert_eq!(allowances(task).await, (true, true));

    *queue().await.cancellable.lock().unwrap() = Some(Err(crate::conflict::github_unavailable()));
    for body in [&b""[..], br#"{"force": true}"#] {
        requested(&fake, task, body).await;
        assert_eq!(allowances(task).await, (true, true));
        untouched(&fake, task).await;
        assert!(tasks::find(task).await.unwrap().attention.is_none());
    }

    // Answered: the new attempt has its wake, and the person's request replaces the retry.
    *queue().await.cancellable.lock().unwrap() = None;
    requested(&fake, task, b"").await;
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    let retry = crate::retries::get(task, crate::retries::RetryKind::Publish);
    assert!(retry.await.unwrap().is_none());
}

/// The first cancel was held, and the repeated one found the work safe and closed the pull request before the Hub
/// restarted. The old hold is settled by then, so the reconciliation of the closed pull request finishes the cancel.
#[laravel::test(app = app)]
async fn a_hold_settled_by_a_repeated_cancel_does_not_strand_it_after_a_restart(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(checkout(&|work| work["stashes"] = json!(1))));
    requested(&fake, task, b"").await;
    held_open(&fake, task, "1 stash(es)").await;

    // Settled before the close, not with it: GitHub fails right there, and the hold is gone already.
    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    *queue().await.close.lock().unwrap() = Some(Err(crate::conflict::github_unavailable()));
    requested(&fake, task, b"").await;
    assert!(tasks::find(task).await.unwrap().attention.is_none());
    assert_eq!(heads(task).await, [OTHER]);

    // Held again, then closed, and cut off before the Instance was removed.
    tasks_store::flag(
        task,
        AttentionReason::UnsavedWork,
        Some("An earlier cancel was held."),
        Utc::now(),
    )
    .await
    .unwrap();
    *queue().await.close.lock().unwrap() = None;
    *fake.destroy_refusal.lock().unwrap() =
        Some(Refusal::new(503, "node.unavailable", "The Hub stopped."));
    requested(&fake, task, b"").await;
    assert_eq!(status(task).await, TaskStatus::WaitingForReview);
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    *fake.destroy_refusal.lock().unwrap() = None;
    let closed = Some(Ok(PullRequestState::ClosedUnmerged));
    queue().await.state.lock().unwrap().clone_from(&closed);
    queue()
        .await
        .cancellable
        .lock()
        .unwrap()
        .clone_from(&closed);
    crate::merged::after_close(fake.host(), task).await.unwrap();
    settle(&fake).await;
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 1);
}

/// The repeated cancel spent its wake, found the work safe and cleared the old hold, and the Instance slept again while
/// GitHub closed the pull request. The last check cannot read it: it holds the task anew, so that the reconciliation of
/// the closed pull request leaves it to a person.
#[laravel::test(app = app)]
async fn an_instance_that_sleeps_while_the_pull_request_closes_is_held_anew(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(checkout(&|work| work["stashes"] = json!(1))));
    requested(&fake, task, b"").await;
    held_open(&fake, task, "1 stash(es)").await;

    *fake.work_reply.lock().unwrap() = Some(Ok(unpublished(OTHER)));
    *fake.power.lock().unwrap() = "asleep";
    let sleeper = Arc::clone(&fake);
    *queue().await.during_close.lock().unwrap() = Some(Box::new(move || {
        *sleeper.power.lock().unwrap() = "asleep";
    }));
    requested(&fake, task, b"").await;
    assert_eq!(queue().await.closed.lock().unwrap().len(), 1);
    assert_eq!(calls_of(&fake, "instance_wake"), 1);
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);
    let shown = tasks::find(task).await.unwrap().attention;
    let shown = shown.expect("the last check records its own hold");
    assert_eq!(shown.reason, AttentionReason::UnsavedWork);
    let message = shown.message.unwrap();
    assert!(message.contains("the task instance sleeps"), "{message}");

    let closed = Some(Ok(PullRequestState::ClosedUnmerged));
    queue().await.state.lock().unwrap().clone_from(&closed);
    queue()
        .await
        .cancellable
        .lock()
        .unwrap()
        .clone_from(&closed);
    let cancels = operations_of(&fake, lifecycle::CANCEL);
    for _ in 0..3 {
        crate::merged::after_close(fake.host(), task).await.unwrap();
        settle(&fake).await;
    }
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), cancels);

    // A person who asks again gets another wake, and the cancel ends with what was kept before.
    requested(&fake, task, b"").await;
    assert_eq!(calls_of(&fake, "instance_wake"), 2);
    assert_eq!(calls_of(&fake, "preserve_task_branch"), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
}

/// Force proves nothing safe, so what an earlier cancel found stays on the task until it ends.
#[laravel::test(app = app)]
async fn a_forced_cancel_that_fails_keeps_the_hold_it_skipped(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *fake.work_reply.lock().unwrap() = Some(Ok(checkout(&|work| work["stashes"] = json!(1))));
    requested(&fake, task, b"").await;
    *queue().await.close.lock().unwrap() = Some(Err(crate::conflict::github_unavailable()));
    requested(&fake, task, br#"{"force": true}"#).await;
    let shown = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(shown.reason, AttentionReason::UnsavedWork);
    assert!(shown.message.unwrap().contains("1 stash(es)"));
}
