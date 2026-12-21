//! `task:cancel` closes the task's pull request before anything of the task changes (`task/cancel`), and a task pull
//! request closed without a merge cancels its task (`task/publish-and-merge`), against the wake tests' fake Host and
//! merge queue: GitHub that cannot be reached leaves the task, its start attempt, its Instance and its slot as they
//! were; a merge that wins the race is recorded and ends the task as merged; a pending safety wake owns the end.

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
async fn task_cancel_closes_the_pull_request_before_any_teardown(_app: Application) {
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
    assert!(
        !before
            .iter()
            .any(|step| matches!(*step, "task_work" | "task_history" | "instance_destroy")),
        "{before:?}"
    );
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
async fn a_pull_request_github_cannot_close_now_leaves_the_task_as_it_was(_app: Application) {
    let (task, fake) = waiting("awake").await;
    *queue().await.close.lock().unwrap() = Some(Err(crate::conflict::github_unavailable()));
    // With and without force: GitHub is never skipped.
    for check in [teardown::Check::Work, teardown::Check::Skip] {
        let refused = lifecycle::close(&fake.host(), task, lifecycle::End::Cancel, check)
            .await
            .unwrap_err();
        assert_eq!(refused.code, "github.unavailable");
        untouched(&fake, task).await;
    }
    assert_eq!(queue().await.closed.lock().unwrap().len(), 2);
}

#[laravel::test(app = app)]
async fn a_merge_that_wins_the_race_with_task_cancel_ends_a_waiting_task_as_merged(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    *queue().await.close.lock().unwrap() = Some(Ok(merged_into("main")));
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
    // The cancel removed nothing; the merge's own end does, as `tasks.complete`.
    assert_eq!(calls_of(&fake, "instance_destroy"), 0);
    started(&fake, crate::merged::KIND).await;
    assert_eq!(status(task).await, TaskStatus::Completed);
    assert_eq!(calls_of(&fake, "instance_destroy"), 1);
}

#[laravel::test(app = app)]
async fn a_merge_that_wins_the_race_with_task_cancel_is_held_on_a_task_still_at_work(
    _app: Application,
) {
    let (task, fake) = waiting("awake").await;
    store::progress(task, task, TaskStatus::Running)
        .await
        .unwrap();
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
    let (task, fake) = waiting("awake").await;
    // A standalone pull request matches no task.
    assert_eq!(crate::merged::closed_unmerged(1, 99).await.unwrap(), 0);

    // Reopened before the live read: nothing changes.
    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::Open));
    crate::merged::after_close(fake.host(), task).await.unwrap();
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 0);
    assert_eq!(status(task).await, TaskStatus::WaitingForReview);

    *queue().await.state.lock().unwrap() = Some(Ok(PullRequestState::ClosedUnmerged));
    crate::merged::after_close(fake.host(), task).await.unwrap();
    woken(&fake).await;
    assert_eq!(operations_of(&fake, lifecycle::CANCEL), 1);
    assert_eq!(status(task).await, TaskStatus::Cancelled);
    // The unsaved-work check ran before the removal.
    assert_eq!(calls_of(&fake, "task_work"), 1);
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
    // The cancel closed the pull request, then waits for its one safety wake, which the node holds.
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
