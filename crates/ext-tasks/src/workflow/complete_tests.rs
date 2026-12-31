//! `task:complete` ends a task only on a confirmed merge (`task/complete`), against the wake tests' fake Host and merge
//! queue: recorded merge evidence, or a live GitHub read under the task lock that shows the task's pull request merged.
//! An open or closed-unmerged pull request, a task with no publication and GitHub that cannot be read are refused before
//! anything starts, `force` included. A confirmed merge is recorded before the teardown, schedules no second end, runs as
//! `tasks.complete`, refuses `task:cancel` from then on and survives a failed cleanup. Completion never archives.

use orbit_extension::task_merge::{MergedPullRequest, PullRequestState};

use orbit_extension::task_pull_requests::TaskPullRequests as _;

use super::*;
use crate::teardown::EndInput;

/// The merge commit GitHub created on `main`.
const MERGE_COMMIT: &str = "fedcba9876543210fedcba9876543210fedcba98";

async fn queue() -> Arc<MergeQueue> {
    laravel::container::resolve::<MergeQueue>()
        .await
        .unwrap()
        .into()
}

/// GitHub answers `state` for the task's pull request.
async fn github(state: HostResult<PullRequestState>) {
    *queue().await.state.lock().unwrap() = Some(state);
}

fn merged_into(base: &str) -> PullRequestState {
    PullRequestState::Merged(MergedPullRequest {
        base_branch: base.into(),
        head: Some(commit(HEAD)),
        merged_at: Utc::now() - TimeDelta::minutes(5),
        merge_commit_sha: Some(MERGE_COMMIT.into()),
    })
}

/// A published task waiting for review on its open pull request #7, its task instance awake.
async fn waiting() -> (Row, Arc<Fake>) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    (tasks::find(group.id).await.unwrap(), fake)
}

async fn complete(fake: &Arc<Fake>, task: i64, body: &[u8]) -> HostResult<()> {
    lifecycle::end(
        fake.host(),
        task,
        lifecycle::End::Complete,
        EndInput::parse(body).unwrap(),
    )
    .await
    .map(drop)
}

async fn evidence(task: i64) -> (Option<String>, Option<String>, Option<String>) {
    let row = tasks_store::sql(
        "SELECT merged_at, merge_commit_sha, archived_at FROM tasks WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    (
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    )
}

/// The task is still open with its Instance, and nothing ran on it.
async fn untouched(fake: &Fake, task: i64) {
    let row = tasks::find(task).await.unwrap();
    assert_eq!(
        tasks::status_of(&row).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert!(row.merged_at.is_none());
    assert_eq!(
        tasks_store::task_instance(task)
            .await
            .unwrap()
            .and_then(|binding| binding.instance_id),
        Some(INSTANCE)
    );
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(fake.operation_inputs().len(), 0);
}

/// Waits for every Operation the fake started to finish, and for background work they spawned.
async fn settle(fake: &Fake) {
    tokio::time::sleep(Duration::from_millis(20)).await;
    let ids: Vec<Uuid> = fake
        .operations
        .lock()
        .unwrap()
        .iter()
        .map(|run| run.facts.id)
        .collect();
    for id in ids {
        fake.settle(id).await;
    }
}

#[laravel::test(app = app)]
async fn task_complete_refuses_an_open_or_closed_unmerged_pull_request(_app: Application) {
    let (group, fake) = waiting().await;
    for state in [PullRequestState::Open, PullRequestState::ClosedUnmerged] {
        github(Ok(state.clone())).await;
        for body in [&b""[..], br#"{"force": true}"#] {
            let refused = complete(&fake, group.id, body).await.unwrap_err();
            assert_eq!(
                (refused.status, refused.code),
                (409, "tasks.not_merged"),
                "{state:?}"
            );
        }
    }
    // Merged into another branch than the default: the work is not on `main`.
    github(Ok(merged_into("release"))).await;
    let refused = complete(&fake, group.id, b"").await.unwrap_err();
    assert_eq!(refused.code, "tasks.not_merged");
    assert_eq!(*queue().await.state_reads.lock().unwrap(), 5);
    untouched(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn task_complete_fails_closed_while_github_cannot_be_read(_app: Application) {
    let (group, fake) = waiting().await;
    for body in [&b""[..], br#"{"force": true}"#] {
        let refused = complete(&fake, group.id, body).await.unwrap_err();
        assert_eq!((refused.status, refused.code), (503, "github.unavailable"));
    }
    untouched(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn task_complete_refuses_a_task_with_no_publication_without_asking_github(_app: Application) {
    let (group, fake) = waiting().await;
    tasks_store::sql("DELETE FROM task_publications WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    github(Ok(merged_into("main"))).await;
    let refused = complete(&fake, group.id, b"").await.unwrap_err();
    assert_eq!(refused.code, "tasks.not_merged");
    assert_eq!(*queue().await.state_reads.lock().unwrap(), 0);
    untouched(&fake, group.id).await;
}

/// The merged webhook never arrived: `task:complete` reads the merge from GitHub, records it with its merge commit
/// before the teardown, and ends the task as `tasks.complete`, with no second end scheduled. A repeated `task:complete`
/// and a late delivery of the webhook change nothing.
#[laravel::test(app = app)]
async fn task_complete_confirms_a_missed_merge_live_and_records_it_before_the_teardown(
    _app: Application,
) {
    let (group, fake) = waiting().await;
    github(Ok(merged_into("main"))).await;
    complete(&fake, group.id, b"").await.unwrap();
    settle(&fake).await;

    let (merged_at, merge_commit, archived_at) = evidence(group.id).await;
    assert!(merged_at.is_some());
    assert_eq!(merge_commit.as_deref(), Some(MERGE_COMMIT));
    assert_eq!(archived_at, None, "completion never archives");
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_none()
    );
    let kinds: Vec<String> = fake
        .operation_inputs()
        .into_iter()
        .map(|(_, kind, _)| kind)
        .collect();
    assert_eq!(kinds, [crate::merged::KIND]);
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| **c == "instance_destroy")
            .count(),
        1
    );

    // Repeated: recorded evidence admits it without GitHub, and it ends nothing twice.
    complete(&fake, group.id, b"").await.unwrap();
    settle(&fake).await;
    assert_eq!(*queue().await.state_reads.lock().unwrap(), 1);
    // The webhook arrives late: the task is ended, so nothing is recorded or run.
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            Some(MERGE_COMMIT.into()),
            Some(Utc::now()),
        )
        .await
        .unwrap();
    settle(&fake).await;
    assert_eq!(evidence(group.id).await.0, merged_at);
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| **c == "instance_destroy")
            .count(),
        1
    );
}

/// A live-confirmed merge whose teardown is held by unsaved work keeps the recorded merge: `force` then skips only the
/// unsaved-work check, never the merge.
#[laravel::test(app = app)]
async fn a_live_confirmed_merge_held_by_unsaved_work_keeps_its_evidence(_app: Application) {
    let (group, fake) = waiting().await;
    github(Ok(merged_into("main"))).await;
    *fake.work_reply.lock().unwrap() = Some(Ok(serde_json::from_value(json!({
        "readAt": "2026-12-18T10:00:00.000Z", "state": "dirty", "truncated": false,
        "checkouts": [{
            "path": orbit_proto::INSTANCE_WORKSPACE, "projectId": null, "threadIds": [], "reason": null,
            "work": {
                "state": "dirty", "branch": "task", "headCommit": HEAD, "hasRemote": true,
                "hasUpstream": true, "aheadOfUpstream": 0, "behindUpstream": 0, "stashes": 0,
                "unpushed": {"count": 0, "head": 0, "branches": [], "commits": [], "truncated": false},
                "uncommitted": {"files": 1, "insertions": 0, "deletions": 0,
                                "paths": ["notes.txt"], "truncated": false}
            }
        }]
    }))
    .unwrap()));
    complete(&fake, group.id, b"").await.unwrap();
    settle(&fake).await;
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(
        tasks::status_of(&row).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert_eq!(
        row.attention.map(|a| a.reason),
        Some(AttentionReason::UnsavedWork)
    );
    let (merged_at, merge_commit, _) = evidence(group.id).await;
    assert!(merged_at.is_some());
    assert_eq!(merge_commit.as_deref(), Some(MERGE_COMMIT));

    // GitHub is gone now: the recorded merge still admits the forced end.
    *queue().await.state.lock().unwrap() = None;
    complete(&fake, group.id, br#"{"force": true}"#)
        .await
        .unwrap();
    settle(&fake).await;
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    assert_eq!(evidence(group.id).await.0, merged_at);
    assert_eq!(*queue().await.state_reads.lock().unwrap(), 1);
}

/// Once a merge is recorded `task:cancel` is refused, also while its cleanup failed; `task:complete` retries the
/// cleanup without losing `merged_at` or the merge commit, and never archives.
#[laravel::test(app = app)]
async fn task_cancel_is_refused_after_a_merge_and_task_complete_retries_a_failed_cleanup(
    _app: Application,
) {
    let (group, fake) = waiting().await;
    github(Ok(merged_into("main"))).await;
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "Node dev is offline.",
    ));
    complete(&fake, group.id, b"").await.unwrap();
    settle(&fake).await;
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(
        row.attention.as_ref().map(|a| a.reason),
        Some(AttentionReason::CleanupFailed)
    );
    let recorded = evidence(group.id).await;
    assert!(recorded.0.is_some());
    assert_eq!(recorded.1.as_deref(), Some(MERGE_COMMIT));

    for body in [&b""[..], br#"{"force": true}"#] {
        let refused = lifecycle::end(
            fake.host(),
            group.id,
            lifecycle::End::Cancel,
            EndInput::parse(body).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (409, "tasks.not_cancellable")
        );
    }
    // The passive check the read offers actions with agrees.
    let row = tasks::find(group.id).await.unwrap();
    assert!(lifecycle::End::Cancel.check(&row).is_err());
    assert!(lifecycle::End::Complete.check(&row).is_ok());

    *fake.destroy_refusal.lock().unwrap() = None;
    *queue().await.state.lock().unwrap() = None;
    complete(&fake, group.id, b"").await.unwrap();
    settle(&fake).await;
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    assert_eq!(evidence(group.id).await, recorded);
    assert_eq!(*queue().await.state_reads.lock().unwrap(), 1);
}

/// A merge recorded while a cancel tears the task down wins: the task ends completed with its merge evidence.
#[laravel::test(app = app)]
async fn a_merge_recorded_during_a_cancel_ends_the_task_completed(_app: Application) {
    let (group, fake) = waiting().await;
    let merged = Arc::new(tokio::sync::Notify::new());
    {
        let merged = Arc::clone(&merged);
        let project = group.project_id;
        *fake.before_destroy.lock().unwrap() = Some(Arc::new(move || {
            let merged = Arc::clone(&merged);
            Box::pin(async move {
                crate::merged::PullRequests
                    .merged(
                        project,
                        7,
                        Some("main".into()),
                        Some(commit(HEAD)),
                        Some(MERGE_COMMIT.into()),
                        Some(Utc::now()),
                    )
                    .await
                    .unwrap();
                merged.notify_one();
            })
        }));
    }
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap();
    merged.notified().await;
    settle(&fake).await;
    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    let (merged_at, merge_commit, archived_at) = evidence(group.id).await;
    assert!(merged_at.is_some());
    assert_eq!(merge_commit.as_deref(), Some(MERGE_COMMIT));
    assert_eq!(archived_at, None);
}
