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

/// On `auto_merge: off` (both explicit `"off"` and default absent settings row), publishing a ready (non-draft) pull
/// request transitions the task directly to `completed` without `merged_at` and destroys its task Instance.
#[laravel::test(app = app)]
async fn auto_merge_off_ready_pr_publish_completes_immediately_and_destroys_instance(
    _app: Application,
) {
    for explicit_row in [true, false] {
        let group = task_with_instance().await;
        if explicit_row {
            set_auto_merge(group.project_id, "off").await;
        } else {
            tasks_store::sql("DELETE FROM task_project_settings WHERE project_id = ?1")
                .unwrap()
                .bind(group.project_id)
                .statement()
                .await
                .unwrap();
        }
        approved_unpublished(&group, None).await;
        let fake = fake("awake").await;
        let destroys_before = fake
            .calls()
            .iter()
            .filter(|c| **c == "instance_destroy")
            .count();
        publish::schedule(fake.host(), group.id);
        for _ in 0..400 {
            settle(&fake).await;
            let row = tasks::find(group.id).await.unwrap();
            if tasks::status_of(&row).unwrap() == TaskStatus::Completed
                && tasks_store::task_instance(group.id)
                    .await
                    .unwrap()
                    .is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let row = tasks::find(group.id).await.unwrap();
        assert_eq!(
            tasks::status_of(&row).unwrap(),
            TaskStatus::Completed,
            "explicit_row={explicit_row}"
        );
        assert!(row.merged_at.is_none());
        assert!(
            tasks_store::task_instance(group.id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|c| **c == "instance_destroy")
                .count()
                - destroys_before,
            1
        );
        // Clean up for the second loop iteration.
        tasks_store::sql("DELETE FROM tasks")
            .unwrap()
            .statement()
            .await
            .unwrap();
        tasks_store::sql("DELETE FROM projects")
            .unwrap()
            .statement()
            .await
            .unwrap();
    }
}

/// On `auto_merge: off`, `task:complete` succeeds on a published ready pull request without requiring `merged_at`,
/// while refusing missing, draft, unready managed-draft, or closed-unmerged pull requests with `409 tasks.not_ready`.
#[laravel::test(app = app)]
async fn auto_merge_off_task_complete_accepts_ready_pr_and_refuses_not_ready(_app: Application) {
    let (group, fake) = waiting().await;
    set_auto_merge(group.project_id, "off").await;

    // Draft and closed-unmerged pull requests are refused with `409 tasks.not_ready`.
    for state in [PullRequestState::Draft, PullRequestState::ClosedUnmerged] {
        github(Ok(state.clone())).await;
        let refused = complete(&fake, group.id, b"").await.unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (409, "tasks.not_ready"),
            "{state:?}"
        );
    }
    untouched(&fake, group.id).await;

    // An unready managed draft is refused even if GitHub were not consulted.
    tasks_store::sql(
        "UPDATE task_workflows SET state = json_set(state, '$.review.draft', json(?2)) WHERE task_id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .bind(json!({"head": HEAD, "needs_evidence": false, "ci": null, "reviewed": false, "ready": false}).to_string())
    .statement()
    .await
    .unwrap();
    github(Ok(PullRequestState::Open)).await;
    let refused = complete(&fake, group.id, b"").await.unwrap_err();
    assert_eq!((refused.status, refused.code), (409, "tasks.not_ready"));
    tasks_store::sql(
        "UPDATE task_workflows SET state = json_remove(state, '$.review.draft') WHERE task_id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .statement()
    .await
    .unwrap();

    // Missing publication is refused with `409 tasks.not_ready` without asking GitHub.
    let reads_before = *queue().await.state_reads.lock().unwrap();
    tasks_store::sql("DELETE FROM task_publications WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    let refused = complete(&fake, group.id, b"").await.unwrap_err();
    assert_eq!((refused.status, refused.code), (409, "tasks.not_ready"));
    assert_eq!(*queue().await.state_reads.lock().unwrap(), reads_before);

    // Restore publication without `pr_ready_at`: live GitHub `Open` confirms readiness and completes without `merged_at`.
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
    github(Ok(PullRequestState::Open)).await;
    complete(&fake, group.id, b"").await.unwrap();
    settle(&fake).await;

    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    assert!(row.merged_at.is_none());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| **c == "instance_destroy")
            .count(),
        1
    );
}

/// Startup reconciliation (`merged::reconcile`) transitions an existing `waiting_for_review` `auto_merge: off` task
/// with a legacy ready pull request (`pr_ready_at = NULL`, stale `check_failed` attention and `ci_not_green` refusal,
/// sleeping task instance) directly to `completed` and destroys its task instance without waking it.
#[laravel::test(app = app)]
async fn auto_merge_off_startup_reconcile_completes_legacy_ready_task(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    set_auto_merge(group.project_id, "off").await;
    // Simulate a legacy waiting_for_review task like DLF-3: no pr_ready_at, stale hosted-CI attention/refusal, asleep.
    tasks_store::sql("UPDATE task_publications SET pr_ready_at = NULL WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    tasks_store::sql(
        "UPDATE tasks
         SET attention_reason = 'check_failed',
             attention_message = 'Hosted CI failed.',
             attention_since = ?2,
             admission_refusal = 'tasks.pr_merge.ci_not_green',
             admission_refused_head = ?3
         WHERE id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .bind(tasks_store::ts(Utc::now()))
    .bind(HEAD)
    .statement()
    .await
    .unwrap();
    let fake = fake("asleep").await;
    github(Ok(PullRequestState::Open)).await;

    crate::merged::reconcile().await.unwrap();
    for _ in 0..400 {
        settle(&fake).await;
        let row = tasks::find(group.id).await.unwrap();
        if tasks::status_of(&row).unwrap() == TaskStatus::Completed
            && tasks_store::task_instance(group.id)
                .await
                .unwrap()
                .is_none()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let row = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&row).unwrap(), TaskStatus::Completed);
    assert!(row.merged_at.is_none());
    assert!(row.attention.is_none());
    assert!(row.admission_refusal.is_none());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| **c == "instance_destroy")
            .count(),
        1
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| **c == "instance_wake")
            .count(),
        0,
        "parked legacy task should destroy without waking"
    );
}

/// Interrupted async cleanup (Hub restart after `status = 'completed'` committed but before `instance.destroy`
/// finished or recorded `cleanup_failed`) resumes automatically on `merged::reconcile()` without emitting duplicate
/// completion events.
#[laravel::test(app = app)]
async fn interrupted_async_cleanup_resumes_on_reconcile_without_duplicate_completion_events(
    _app: Application,
) {
    let (group, fake) = waiting().await;
    tasks_store::sql(
        "UPDATE tasks
         SET owner_environment_id = 'env', owner_thread_id = 'thread-1',
             status = 'completed', ended_at = ?2, merged_at = ?2
         WHERE id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_delivery_states (task_id, environment_id, thread_id, seen, ended)
         VALUES (?1, 'env', 'thread-1', NULL, 1)",
    )
    .unwrap()
    .bind(group.id)
    .statement()
    .await
    .unwrap();

    crate::merged::reconcile().await.unwrap();
    for _ in 0..400 {
        settle(&fake).await;
        if tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_none()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    crate::deliveries::settled().await;

    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fake.calls()
            .iter()
            .filter(|c| **c == "instance_destroy")
            .count(),
        1
    );
    assert!(
        fake.deliveries.lock().unwrap().is_empty(),
        "resuming interrupted cleanup must emit no duplicate completion events"
    );
}

/// An `auto_merge: off` blocker completed when its ready pull request is published releases a cross-Project dependant
/// immediately, while keeping a same-Project dependant in `Gate::Waiting` (`tasks.blocked`, awaiting merge) until
/// GitHub records the blocker's merge and merge commit.
#[laravel::test(app = app)]
async fn auto_merge_off_blocked_by_releases_cross_project_and_waits_same_project_until_merge(
    _app: Application,
) {
    let (blocker, fake) = waiting().await;
    set_auto_merge(blocker.project_id, "off").await;
    tasks_store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES (2, 'other', 'other', 'OTH', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();

    let same_dep = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: blocker.project_id,
            title: "Same project follow-up",
            brief: "Wait for blocker merge.",
            status: "todo",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: Some(Utc::now()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let cross_dep = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: 2,
            title: "Cross project follow-up",
            brief: "Wait for blocker completion.",
            status: "todo",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: Some(Utc::now()),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    crate::dependencies::set(same_dep, &[blocker.id], Utc::now())
        .await
        .unwrap();
    crate::dependencies::set(cross_dep, &[blocker.id], Utc::now())
        .await
        .unwrap();

    // Complete blocker on ready PR without merging.
    github(Ok(PullRequestState::Open)).await;
    complete(&fake, blocker.id, b"").await.unwrap();
    settle(&fake).await;
    let blocker_row = tasks::find(blocker.id).await.unwrap();
    assert_eq!(
        tasks::status_of(&blocker_row).unwrap(),
        TaskStatus::Completed
    );
    assert!(blocker_row.merged_at.is_none());

    // Cross-project dependant is clear immediately; same-project dependant stays waiting for merge (not unverifiable).
    let cross_gate = crate::dependencies::gate(cross_dep, 2).await.unwrap();
    assert!(cross_gate.clear(), "{cross_gate:?}");
    let same_gate = crate::dependencies::gate(same_dep, blocker.project_id)
        .await
        .unwrap();
    assert_eq!(
        same_gate,
        crate::dependencies::Gate::Waiting {
            ids: vec![blocker.id],
            ended: None,
            wait: crate::dependencies::BlockWait::Merge,
        }
    );

    // Human merges the already-completed blocker's PR: records merge_commit_sha and releases same-project dependant.
    crate::merged::PullRequests
        .merged(
            blocker.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            Some(MERGE_COMMIT.into()),
            Some(Utc::now()),
        )
        .await
        .unwrap();
    let blocker_after = tasks::find(blocker.id).await.unwrap();
    assert!(blocker_after.merged_at.is_some());
    assert_eq!(evidence(blocker.id).await.1.as_deref(), Some(MERGE_COMMIT));
    let same_gate_after = crate::dependencies::gate(same_dep, blocker.project_id)
        .await
        .unwrap();
    assert!(same_gate_after.clear(), "{same_gate_after:?}");
}
