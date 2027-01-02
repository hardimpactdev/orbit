//! A merged pull request ends its task (`task/publish-and-merge`): whoever merged it (Orbit's merge step, GitHub's
//! merge queue, a person), and whatever its merged head.
//!
//! The merged webhook records `merged_at` on the open task that published the pull request, and in the same transaction
//! gives back the Project reservation the task owns ([`crate::reservation`]), then ends the task in the
//! background through the same end as `task:complete` ([`lifecycle::close`]), as the internal Operation
//! `tasks.complete` under the task lock. A task that only waits for review ends at once; nothing is published, and a
//! `publish_failed` flag does not stop it. A task still at work (`running` or `reviewing`) ends at once too when the
//! pull request merged into the default branch at its recorded publication: that commit was reviewed and is now on the
//! default branch, so the round's work has nothing left to land. Merged at another head, or with no head or base known,
//! it is not stopped: its merge is held and flagged `pull_request_merged`, and `task:complete` ends it. Once a merge is
//! recorded `task:cancel` is refused: the merge is the task's result, also when it lands while a cancel runs.
//!
//! The end is looked at again whenever something that may have stopped it is over: at Hub start for every open
//! task with `merged_at`, and when a park or a wake that held the task instance ends. An end whose Instance could not
//! be removed flags `cleanup_failed`; from then on only the automatic retry ([`crate::retries`]), with its backoff and
//! budget, the end of a park or wake that held the Instance, and `task:complete` run it again, keeping `merged_at` and
//! the merge commit. A repeated merged delivery, the merge queue's tick or Hub start leave it alone.
//!
//! The end of a merged task with an owner also starts the owner's next `todo` task whose blockers all completed
//! ([`crate::owner`]).
//!
//! `task:complete` itself needs this evidence ([`confirm`]): a recorded merge, or a live GitHub read under the task lock
//! that shows the task's pull request merged into the default branch, which it records here as the webhook would, before
//! any teardown. Completion never archives the task.
//!
//! A merged head that is no commit Orbit published, an agent delivered or a conflict round published records
//! `external_commit`: someone pushed to the task branch outside Orbit, so the task was neither touchless nor a first
//! pass (`GET /api/v1/task-insights`). A delivery without its head records nothing.
//!
//! A person who changes an open task pull request on GitHub (draft, ready for review, merge queue, reopen) records
//! `external_touch` on the task instead ([`touched`]): the task was not touchless, but its commits are still Orbit's.
//!
//! A merge into the default branch also records `merge_commit_sha`, the commit GitHub's merge created there, when the
//! delivery names a full one; [`deploy`] then follows that commit into the Project's live release, and
//! [`production`] counts how long it took to the first production one.

mod deploy;
mod production;

#[cfg(test)]
pub(crate) use deploy::{after_merge, settled_paged};
pub(crate) use deploy::{reconcile_deployments, settled as deployment_settled};

use std::sync::Arc;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_extension::{
    Host, HostResult, OperationOutput, Refusal,
    counters::CycleEnd,
    task_merge::{MergedPullRequest, PullRequestState},
    task_pull_requests::{PublishingTask, PullRequestRef, TaskPullRequests},
};
use orbit_proto::instance_check::Commit;

use crate::{
    SLUG, counts,
    lifecycle::{self, End},
    model::{AttentionReason, TaskStatus},
    store, tasks, workflow,
};

/// The internal Operation that ends a task whose pull request merged.
pub(crate) const KIND: &str = "tasks.complete";

/// The flag of a merge held while the task is still at work; its end follows once the task only waits.
pub(crate) const HELD: &str = "The pull request merged while the task was still at work. Its agents were not stopped and nothing more is published; the task ends once they finish. Use task:complete to end it now and remove its Instance.";

pub(super) struct PullRequests;

impl TaskPullRequests for PullRequests {
    fn merged(
        &self,
        project: i64,
        number: u64,
        base: Option<String>,
        head: Option<Commit>,
        merge_commit_sha: Option<String>,
        merged_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(merged(
            project,
            number,
            base,
            head,
            merge_commit_sha,
            merged_at,
        ))
    }

    fn touched(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(touched(project, number))
    }

    fn closed_unmerged(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(closed_unmerged(project, number))
    }

    fn published_by(
        &self,
        pulls: Vec<PullRequestRef>,
    ) -> BoxFuture<'_, HostResult<Vec<Option<PublishingTask>>>> {
        Box::pin(async move { Ok(store::card::published_by(&pulls).await?) })
    }
}

async fn host() -> HostResult<Arc<dyn Host>> {
    Ok(laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| Refusal::new(500, "internal", "The Hub Host is unavailable."))?
        .into())
}

/// Records the merge on each open task that published pull request `number` into the Project's default branch, and
/// starts its end. A pull request merged into another branch (its base was retargeted) changes nothing: the work is not
/// on the default branch. A Project with no recorded default branch, or a delivery without its base, is not checked.
/// A merge known to be into the default branch at a task's recorded publication `head` ends that task even while it is
/// still at work, and records `merge_commit_sha` when it is a full commit. A delivery repeated with the commit after
/// one without it fills it in on a task not yet ended. GitHub's time of the merge is filled in on an ended task too, by a
/// delivery that names the merge commit it recorded, and changes nothing else on it.
async fn merged(
    project: i64,
    number: u64,
    base: Option<String>,
    head: Option<Commit>,
    merge_commit_sha: Option<String>,
    merged_at: Option<DateTime<Utc>>,
) -> HostResult<usize> {
    let host = host().await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(0);
    }
    let default = host
        .project_by_id(project)
        .await?
        .and_then(|project| project.default_branch);
    if let (Some(base), Some(default)) = (&base, &default)
        && base != default
    {
        return Ok(0);
    }
    let into_default = base.is_some() && base == default;
    // Only a merge known to be on the default branch names the commit a live release must contain; never the head.
    let merge_commit = merge_commit_sha
        .as_deref()
        .and_then(full_commit)
        .filter(|_| into_default);
    let Ok(number) = i64::try_from(number) else {
        return Ok(0);
    };
    let rows = store::sql(
        "SELECT t.id, json_extract(p.pull_request, '$.commit') = ?3
         FROM task_publications p JOIN tasks t ON t.id = p.task_id
         WHERE t.project_id = ?1 AND t.parent_id IS NULL AND t.ended_at IS NULL
           AND json_extract(p.pull_request, '$.number') = ?2
         ORDER BY t.id",
    )?
    .bind(project)
    .bind(number)
    .bind(head.as_ref().map(Commit::as_str))
    .select()
    .await
    .map_err(crate::database_error)?;
    let open = rows
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<i64>(0)?,
                row.try_get::<Option<bool>>(1)?.unwrap_or(false),
            ))
        })
        .collect::<laravel::Result<Vec<_>>>()
        .map_err(crate::database_error)?;
    // Tasks that completed when their ready pull request was published (`auto_merge: off`) still receive merge
    // evidence when merged later so same-Project dependants and release tracking can proceed.
    let completed = ids(store::sql(
        "SELECT t.id
         FROM task_publications p JOIN tasks t ON t.id = p.task_id
         WHERE t.project_id = ?1 AND t.parent_id IS NULL AND t.status = 'completed' AND t.merged_at IS NULL
           AND json_extract(p.pull_request, '$.number') = ?2
         ORDER BY t.id",
    )?
    .bind(project)
    .bind(number))
    .await?;
    let mut recorded = Recorded::default();
    for &(task, published) in &open {
        let merge_commit = merge_commit.as_deref();
        let head = head.as_ref();
        let one = record(&*host, project, task, head, merge_commit, merged_at).await?;
        recorded.commit |= one.commit;
        recorded.time |= one.time;
        spawn(
            task,
            if into_default && published {
                Trigger::Published
            } else {
                Trigger::Unknown
            },
        )
        .await;
    }
    for &task in &completed {
        let merge_commit = merge_commit.as_deref();
        let head = head.as_ref();
        let one = record(&*host, project, task, head, merge_commit, merged_at).await?;
        recorded.commit |= one.commit;
        recorded.time |= one.time;
        crate::dependencies::released(&host, task).await;
    }
    if let (Some(commit), Some(at)) = (&merge_commit, merged_at) {
        recorded.time |= time_ended(project, number, commit, at).await?;
    }
    follow_deploy(&host, project, recorded);
    Ok(open.len() + completed.len())
}

/// Fills in `at`, GitHub's time of the merge `commit` of pull request `number`, on the ended tasks that merged with it and have
/// none. Answers whether there was one.
async fn time_ended(
    project: i64,
    number: i64,
    commit: &str,
    at: DateTime<Utc>,
) -> HostResult<bool> {
    let timed = store::sql(
        "UPDATE tasks SET merge_time = ?4
         WHERE project_id = ?1 AND parent_id IS NULL AND ended_at IS NOT NULL AND merged_at IS NOT NULL
           AND merge_time IS NULL AND merge_commit_sha = ?3
           AND id IN (SELECT task_id FROM task_publications WHERE json_extract(pull_request, '$.number') = ?2)",
    )?
    .bind(project)
    .bind(number)
    .bind(commit)
    .bind(store::ts(at))
    .update()
    .await
    .map_err(crate::database_error)?;
    Ok(timed > 0)
}

/// What a delivery added to the merges it is about.
#[derive(Clone, Copy, Default)]
struct Recorded {
    /// A merge commit.
    commit: bool,
    /// GitHub's time of a merge.
    time: bool,
}

/// A release that settled before the merge commit was recorded may already contain it. The time alone only measures what is
/// known: it is no reason to compare a release again.
fn follow_deploy(host: &Arc<dyn Host>, project: i64, recorded: Recorded) {
    if !recorded.commit && !recorded.time {
        return;
    }
    let host = Arc::clone(host);
    laravel::task::spawn(async move {
        let followed = if recorded.commit {
            deploy::after_merge(&*host, project).await
        } else {
            deploy::after_time(&*host, project).await
        };
        if let Err(error) = followed {
            tracing::warn!(
                project,
                code = error.code,
                "Could not check the merged commit against settled releases"
            );
        }
    });
}

/// Records the merge evidence on open task `task`, in one transaction with the return of its Project reservation:
/// `merged_at`, the `merge_commit_sha` of a merge known to be into the default branch, and `external_commit` when the
/// merged `head` is no commit Orbit published, an agent delivered or a conflict round published. Evidence already
/// recorded stays; a repeat only fills in a missing merge commit or time. The first record counts the merge in the event
/// counters. Without GitHub's time the task merged now, and `merge_time`, which only ever holds GitHub's, stays empty:
/// nothing is measured to production from it then. Answers what was recorded now of the merge commit and GitHub's time.
async fn record(
    host: &dyn Host,
    project: i64,
    task: i64,
    head: Option<&Commit>,
    merge_commit: Option<&str>,
    merged_at: Option<DateTime<Utc>>,
) -> HostResult<Recorded> {
    tasks::transaction(async {
        let first = store::sql("SELECT merged_at IS NULL FROM tasks WHERE id = ?1")?
            .bind(task)
            .scalar::<bool>()
            .await
            .map_err(crate::database_error)?
            .unwrap_or(false);
        let recorded = store::sql(
            "UPDATE tasks SET merged_at = COALESCE(merged_at, ?2),
                 merge_commit_sha = COALESCE(merge_commit_sha, ?4), updated_at = ?3,
                 external_commit = CASE
                     WHEN ?5 IS NULL OR EXISTS (
                         SELECT 1 FROM task_publications p
                         WHERE p.task_id = ?1 AND lower(json_extract(p.pull_request, '$.commit')) = lower(?5)
                         UNION ALL SELECT 1 FROM task_handoffs h
                         WHERE h.task_id = ?1 AND lower(h.commit_sha) = lower(?5)
                         UNION ALL SELECT 1 FROM task_conflict_rounds r
                         WHERE r.task_id = ?1 AND lower(r.published) = lower(?5))
                     THEN external_commit ELSE 1 END
             WHERE id = ?1 AND (merged_at IS NULL OR (merge_commit_sha IS NULL AND ?4 IS NOT NULL))",
        )?
        .bind(task)
        .bind(store::ts(merged_at.unwrap_or_else(Utc::now)))
        .bind(store::ts(Utc::now()))
        .bind(merge_commit)
        .bind(head.map(Commit::as_str))
        .update()
        .await
        .map_err(crate::database_error)?;
        if recorded > 0 {
            workflow::changed(task).await?;
        }
        let timed = store::sql(
            "UPDATE tasks SET merge_time = ?2 WHERE id = ?1 AND merge_time IS NULL AND ?2 IS NOT NULL
               AND (?3 IS NULL OR merge_commit_sha = ?3)",
        )?
        .bind(task)
        .bind(merged_at.map(store::ts))
        .bind(merge_commit)
        .update()
        .await
        .map_err(crate::database_error)?;
        // The merge is the task's durable end: its Project reservation goes with this record, before the end and
        // the removal of its Instance run, and only if this task owns it.
        crate::reservation::release(task).await?;
        if first {
            let cycle = counts::cycle_ms(task, CycleEnd::Merge).await?;
            host.count_task_merge(project, cycle).await?;
        }
        Ok(Recorded {
            commit: recorded > 0 && merge_commit.is_some(),
            time: timed > 0,
        })
    })
    .await
}

/// Whether `task`'s published head still holds a carried approval whose hosted CI has not been verified yet.
async fn ready_hosted_pending(task: i64) -> HostResult<bool> {
    let Some(pull) = crate::publish::pull_request(task).await? else {
        return Ok(false);
    };
    workflow::carry::hosted_pending(task, &pull.commit).await
}

/// Whether `row` satisfies the completion prerequisite: a confirmed merge, or (when `auto_merge` is off) a recorded
/// ready pull request publication whose carried hosted-CI requirement (if any) is verified.
pub(crate) async fn ready_to_complete(row: &store::Row) -> HostResult<bool> {
    if row.merged_at.is_some() {
        return Ok(true);
    }
    if crate::maintenance::settings::auto_merge(row.project_id).await? {
        return Ok(false);
    }
    Ok(crate::publish::ready_publication(row.id).await? && !ready_hosted_pending(row.id).await?)
}

/// Whether `task` is open, `waiting_for_review`, not in an interactive edit loop, not waiting on or held by
/// teardown, and not waiting on carried hosted-CI verification, so an `auto_merge: off` ready publication can complete
/// it immediately.
pub(crate) async fn can_auto_complete_ready(task: i64) -> HostResult<bool> {
    let Some(row) = store::get(task)
        .await?
        .filter(|row| row.parent_id.is_none() && row.ended_at.is_none())
    else {
        return Ok(false);
    };
    Ok(tasks::status_of(&row)? == TaskStatus::WaitingForReview
        && !workflow::interactive_editing(task).await?
        && store::teardown(task).await?.is_none()
        && !crate::teardown::holds(&row).await?
        && !ready_hosted_pending(task).await?)
}

/// Whether `task` has already ended or is about to complete immediately on ready publication (`auto_merge: off`), so
/// post-publish merge-queue inspection and parking should step aside.
pub(crate) async fn ready_auto_complete(task: i64) -> HostResult<bool> {
    let Some(row) = store::get(task).await? else {
        return Ok(true);
    };
    if row.ended_at.is_some() {
        return Ok(true);
    }
    Ok(tasks::status_of(&row)? == TaskStatus::WaitingForReview
        && !workflow::interactive_editing(task).await?
        && !crate::maintenance::settings::auto_merge(row.project_id).await?
        && crate::publish::ready_publication(task).await?
        && !ready_hosted_pending(task).await?)
}

/// Projects that have a completed `auto_merge: off` task awaiting human merge while a same-Project `todo` dependant
/// waits on it.
pub(crate) async fn completed_unmerged_blocker_projects() -> HostResult<Vec<i64>> {
    ids(store::sql(
        "SELECT DISTINCT b.project_id
         FROM tasks b
         JOIN task_publications p ON p.task_id = b.id
         JOIN task_dependencies d ON d.blocker_id = b.id AND d.blocker_deleted_at IS NULL
         JOIN tasks t ON t.id = d.task_id
         WHERE b.parent_id IS NULL AND b.status = 'completed' AND b.merged_at IS NULL
           AND t.parent_id IS NULL AND t.status = 'todo' AND t.project_id = b.project_id
         ORDER BY b.project_id",
    )?)
    .await
}

/// Completed `auto_merge: off` tasks in `project` awaiting human merge while a same-Project `todo` dependant waits.
pub(crate) async fn completed_unmerged_blockers(project: i64) -> HostResult<Vec<(i64, u64)>> {
    let rows = store::sql(
        "SELECT DISTINCT b.id, json_extract(p.pull_request, '$.number')
         FROM tasks b
         JOIN task_publications p ON p.task_id = b.id
         JOIN task_dependencies d ON d.blocker_id = b.id AND d.blocker_deleted_at IS NULL
         JOIN tasks t ON t.id = d.task_id
         WHERE b.project_id = ?1 AND b.parent_id IS NULL AND b.status = 'completed' AND b.merged_at IS NULL
           AND t.parent_id IS NULL AND t.status = 'todo' AND t.project_id = b.project_id
         ORDER BY b.id",
    )?
    .bind(project)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let task: i64 = row.try_get(0).map_err(crate::database_error)?;
        let number: i64 = row.try_get(1).map_err(crate::database_error)?;
        if let Ok(number) = u64::try_from(number) {
            out.push((task, number));
        }
    }
    Ok(out)
}

/// `task:complete` admission under the task lock (`task/complete`):
/// - When `auto_merge` is `on`: requires recorded merge evidence, or a live GitHub read showing the task's pull
///   request merged into the Project's default branch. Refuses with `tasks.not_merged` otherwise.
/// - When `auto_merge` is `off`: requires a published ready (non-draft) pull request (recorded, or read live from
///   GitHub as open and non-draft, or merged into the default branch). Refuses with `tasks.not_ready` if no ready
///   pull request exists (no publication, draft pull request, unready managed draft, or closed-unmerged pull request).
///
/// GitHub that cannot be read refuses with `github.unavailable`: neither a merge nor readiness is assumed.
pub(crate) async fn confirm(host: &Arc<dyn Host>, row: &store::Row) -> HostResult<()> {
    // A completed task only confirms its end (or retries its async Instance cleanup).
    if row.merged_at.is_some() || tasks::status_of(row)? == TaskStatus::Completed {
        return Ok(());
    }
    let auto_merge_on = crate::maintenance::settings::auto_merge(row.project_id).await?;
    let refusal = || {
        if auto_merge_on {
            not_merged()
        } else {
            not_ready()
        }
    };
    if !auto_merge_on
        && crate::publish::ready_publication(row.id).await?
        && !ready_hosted_pending(row.id).await?
    {
        return Ok(());
    }
    let Some(number) = crate::publish::pull_request(row.id)
        .await?
        .map(|pull| pull.number)
    else {
        return Err(refusal());
    };
    if !auto_merge_on && workflow::draft(row.id).await?.is_some_and(|d| !d.ready) {
        return Err(not_ready());
    }
    let live = match crate::conflict::merge_queue()
        .await?
        .pull_state(row.project_id, number)
        .await
    {
        Ok(live) => live,
        Err(error) if error.code == "extension.disabled" => return Err(error),
        Err(error) if error.status >= 500 => return Err(crate::conflict::github_unavailable()),
        // A pull request outside the Project's repository or not opened by the App cannot be confirmed.
        Err(_) => return Err(refusal()),
    };
    match live {
        PullRequestState::Merged(merged) => {
            if !record_live(host, row.project_id, row.id, &merged).await? {
                return Err(refusal());
            }
            Ok(())
        }
        PullRequestState::Open if !auto_merge_on && !ready_hosted_pending(row.id).await? => {
            crate::publish::record_ready_if_missing(row.id, Utc::now()).await?;
            Ok(())
        }
        _ => Err(refusal()),
    }
}

/// The refusal for an open task that does not satisfy its completion prerequisite.
pub(crate) async fn not_completable_refusal(row: &store::Row) -> HostResult<Refusal> {
    if crate::maintenance::settings::auto_merge(row.project_id).await? {
        Ok(not_merged())
    } else {
        Ok(not_ready())
    }
}

/// `task:complete` on an `auto_merge: off` task with no published ready pull request.
pub(crate) fn not_ready() -> Refusal {
    Refusal::conflict(
        "tasks.not_ready",
        "The task has no published ready pull request. Publish a ready pull request before completing the task, or cancel it to stop without one.",
    )
}

/// Records a merge GitHub shows live for task `task`'s pull request, as its webhook would, and follows its merge commit
/// into the Project's releases. A merge into another branch than the Project's default does not put the work there: it
/// records nothing and answers `false`. A Project with no recorded default branch is not checked.
pub(crate) async fn record_live(
    host: &Arc<dyn Host>,
    project: i64,
    task: i64,
    merged: &MergedPullRequest,
) -> HostResult<bool> {
    let default = host
        .project_by_id(project)
        .await?
        .and_then(|project| project.default_branch);
    if default
        .as_ref()
        .is_some_and(|default| *default != merged.base_branch)
    {
        return Ok(false);
    }
    let merge_commit = merged
        .merge_commit_sha
        .as_deref()
        .and_then(full_commit)
        .filter(|_| default.is_some());
    let recorded = record(
        &**host,
        project,
        task,
        merged.head.as_ref(),
        merge_commit.as_deref(),
        Some(merged.merged_at),
    )
    .await?;
    follow_deploy(host, project, recorded);
    Ok(true)
}

/// `task:complete` on a task whose pull request is not confirmed merged.
pub(crate) fn not_merged() -> Refusal {
    Refusal::conflict(
        "tasks.not_merged",
        "The task's pull request has not merged. Complete a task once GitHub shows its pull request merged into the default branch; cancel it to stop it without a merge.",
    )
}

/// Records `external_touch` on each open task that published pull request `number`, once. It changes nothing a task
/// shows, so its `updated_at` stays.
async fn touched(project: i64, number: u64) -> HostResult<usize> {
    if !host().await?.extension_enabled(SLUG).await? {
        return Ok(0);
    }
    let Ok(number) = i64::try_from(number) else {
        return Ok(0);
    };
    let touched = store::sql(
        "UPDATE tasks SET external_touch = 1
         WHERE project_id = ?1 AND parent_id IS NULL AND ended_at IS NULL AND external_touch = 0
           AND id IN (SELECT p.task_id FROM task_publications p
                      WHERE json_extract(p.pull_request, '$.number') = ?2)",
    )?
    .bind(project)
    .bind(number)
    .update()
    .await
    .map_err(crate::database_error)?;
    Ok(usize::try_from(touched).unwrap_or(usize::MAX))
}

/// Pull request `number` closed without merging (`task/publish-and-merge`): each open task that published it, with no
/// recorded merge, is looked at in the background once its task lock is free ([`after_close`]). Answers how many tasks
/// matched; a standalone pull request matches none.
pub(crate) async fn closed_unmerged(project: i64, number: u64) -> HostResult<usize> {
    let host = host().await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(0);
    }
    let Ok(number) = i64::try_from(number) else {
        return Ok(0);
    };
    let open = ids(store::sql(
        "SELECT t.id FROM task_publications p JOIN tasks t ON t.id = p.task_id
         WHERE t.project_id = ?1 AND t.parent_id IS NULL AND t.ended_at IS NULL AND t.merged_at IS NULL
           AND json_extract(p.pull_request, '$.number') = ?2
         ORDER BY t.id",
    )?
    .bind(project)
    .bind(number))
    .await?;
    for &task in &open {
        let host = Arc::clone(&host);
        let pending = crate::park::pending_follow_up().await;
        laravel::task::spawn(async move {
            let _pending = pending;
            if let Err(error) = after_close(host, task).await {
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not cancel the task whose pull request closed unmerged"
                );
            }
        });
    }
    Ok(open.len())
}

/// Cancels open task `task` whose pull request closed without merging, under its task lock, as `tasks.cancel` with the
/// unsaved-work check. A task that ended or merged meanwhile, or whose end already waits for its safety wake or holds
/// unsaved work, is left alone. GitHub is read live first: a pull request reopened since changes nothing, and one that
/// merged into the default branch records the merge and ends as merged instead.
pub(crate) async fn after_close(host: Arc<dyn Host>, task: i64) -> HostResult<()> {
    // Waits for any cancel, start, publication or other end that holds the task: a `task:cancel` that closed this pull
    // request itself ends the task first.
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let Some(row) = store::get(task)
        .await?
        .filter(|row| row.parent_id.is_none() && row.ended_at.is_none() && row.merged_at.is_none())
    else {
        return Ok(());
    };
    // The safety wake owns a pending end; its own end runs the cancel once. An end that already found unsaved work waits
    // for a person: every reconciliation of the closed pull request would only find the same work again.
    if store::teardown(task).await?.is_some() || crate::teardown::holds(&row).await? {
        return Ok(());
    }
    let Some(number) = crate::publish::pull_request(task)
        .await?
        .map(|pull| pull.number)
    else {
        return Ok(());
    };
    match crate::conflict::merge_queue()
        .await?
        .pull_state(row.project_id, number)
        .await?
    {
        PullRequestState::Open | PullRequestState::Draft => Ok(()),
        PullRequestState::Merged(merged) => {
            if record_live(&host, row.project_id, task, &merged).await? {
                drop(lock);
                schedule(task).await;
            }
            Ok(())
        }
        _ => {
            // The cancel can be held: a read of the task must not wait for a closed pull request meanwhile.
            crate::pulls::state::closed(row.project_id, number).await?;
            let worker = Arc::clone(&host);
            host.start_internal_operation_with_input(
                lifecycle::CANCEL,
                crate::operation_input(task),
                lock,
                Box::pin(async move {
                    lifecycle::close(&worker, task, End::Cancel, crate::teardown::Check::Work)
                        .await?;
                    crate::recovery::output(task, None).await
                }),
            )
            .await?;
            Ok(())
        }
    }
}

/// `text` as a full lowercase commit, or `None` when it is not one.
fn full_commit(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_lowercase();
    (text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())).then_some(text)
}

/// At Hub start:
/// 1. Every open task with a recorded merge finishes ending (or keeps its hold).
/// 2. Every completed task whose async Instance removal was interrupted (still has a `task_instances` row and is not
///    waiting on `cleanup_failed` retry backoff) resumes its cleanup.
/// 3. Every open `waiting_for_review` task on an `auto_merge: off` Project with a published pull request is reconciled
///    to `completed` once its pull request is confirmed ready (non-draft).
pub(crate) async fn reconcile() -> HostResult<()> {
    let open = ids(store::sql(
        "SELECT id FROM tasks
         WHERE parent_id IS NULL AND ended_at IS NULL AND merged_at IS NOT NULL ORDER BY id",
    )?)
    .await?;
    for task in open {
        schedule(task).await;
    }
    let interrupted_cleanups = ids(store::sql(
        "SELECT t.id FROM tasks t JOIN task_instances b ON b.task_id = t.id
         WHERE t.parent_id IS NULL AND t.status = 'completed'
           AND COALESCE(t.attention_reason, '') <> 'cleanup_failed'
         ORDER BY t.id",
    )?)
    .await?;
    for task in interrupted_cleanups {
        spawn(task, Trigger::CleanupInterrupted).await;
    }
    let auto_merge_off_rows = store::sql(
        "SELECT t.id, p.pr_ready_at IS NOT NULL
         FROM tasks t
         JOIN task_publications p ON p.task_id = t.id
         WHERE t.parent_id IS NULL AND t.ended_at IS NULL AND t.merged_at IS NULL
           AND t.status = 'waiting_for_review'
           AND NOT EXISTS (
               SELECT 1 FROM task_project_settings s
               WHERE s.project_id = t.project_id AND s.auto_merge = 'on'
           )
         ORDER BY t.id",
    )?
    .select()
    .await
    .map_err(crate::database_error)?;
    for row in auto_merge_off_rows {
        let task: i64 = row.try_get(0).map_err(crate::database_error)?;
        let ready: bool = row
            .try_get::<Option<bool>>(1)
            .map_err(crate::database_error)?
            .unwrap_or(false);
        if ready {
            schedule_ready(task).await;
        } else {
            spawn_reconcile_ready(task).await;
        }
    }
    Ok(())
}

/// Checks an open `waiting_for_review` `auto_merge: off` task whose publication lacks `pr_ready_at` (for example,
/// published before `pr_ready_at` was stamped on direct ready publications) against GitHub under its task lock.
async fn spawn_reconcile_ready(task: i64) {
    let pending = crate::park::pending_follow_up().await;
    laravel::task::spawn(async move {
        let _pending = pending;
        if let Err(error) = reconcile_ready_task(task).await {
            tracing::warn!(
                task,
                code = error.code,
                "Could not reconcile ready auto_merge: off task"
            );
        }
    });
}

async fn reconcile_ready_task(task: i64) -> HostResult<()> {
    let host = host().await?;
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let Some(row) = store::get(task)
        .await?
        .filter(|row| row.parent_id.is_none() && row.ended_at.is_none() && row.merged_at.is_none())
    else {
        return Ok(());
    };
    if tasks::status_of(&row)? != TaskStatus::WaitingForReview
        || workflow::interactive_editing(task).await?
        || crate::maintenance::settings::auto_merge(row.project_id).await?
        || store::teardown(task).await?.is_some()
        || crate::teardown::holds(&row).await?
        || workflow::draft(task).await?.is_some_and(|d| !d.ready)
    {
        return Ok(());
    }
    let Some(number) = crate::publish::pull_request(task)
        .await?
        .map(|pull| pull.number)
    else {
        return Ok(());
    };
    let live = match crate::conflict::merge_queue()
        .await?
        .pull_state(row.project_id, number)
        .await
    {
        Ok(live) => live,
        Err(error) if error.code == "extension.disabled" => return Ok(()),
        Err(error) => return Err(error),
    };
    match live {
        PullRequestState::Open => {
            if ready_hosted_pending(task).await? {
                return Ok(());
            }
            crate::publish::record_ready_if_missing(task, Utc::now()).await?;
            orbit_extension::task_merge::TaskReviews::set_admission_refusal(
                &crate::merge::Reviews,
                task,
                None,
            )
            .await?;
            drop(lock);
            schedule_ready(task).await;
        }
        PullRequestState::Merged(merged) => {
            if record_live(&host, row.project_id, task, &merged).await? {
                drop(lock);
                schedule(task).await;
            }
        }
        PullRequestState::ClosedUnmerged => {
            drop(lock);
            closed_unmerged(row.project_id, number).await?;
        }
        _ => {}
    }
    Ok(())
}

/// After a park or a wake that held task `task`'s task instance: an end or cleanup the hold refused runs now.
pub(crate) async fn after_hold(task: i64) -> HostResult<()> {
    let Some(row) = store::get(task)
        .await?
        .filter(|row| row.parent_id.is_none())
    else {
        return Ok(());
    };
    let pending_cleanup = tasks::status_of(&row)? == TaskStatus::Completed
        && store::task_instance(task).await?.is_some();
    if pending_cleanup || (row.ended_at.is_none() && ready_to_complete(&row).await?) {
        spawn(task, Trigger::Hold).await;
    }
    Ok(())
}

/// What triggered a completion or async cleanup run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// The task's recorded publication merged into the Project's default branch.
    Published,
    /// Another head merged, or a head or base the delivery did not name.
    Unknown,
    /// A ready (non-draft) pull request was published or promoted on an `auto_merge: off` Project.
    Ready,
    /// The end a failed Instance removal cut off: it was authorized, so a task still flagged `cleanup_failed` runs
    /// cleanup again while its claimed retry row still holds this `attempts` count with `last_error IS NULL`.
    Cleanup(u32),
    /// One node-return attempt after the automatic cleanup budget was spent: runs only while still flagged
    /// `cleanup_failed` with no active `cleanup` retry row, and leaves `task_retries` empty if it fails again.
    CleanupOnce,
    /// Hub restart recovery for a completed task whose Instance removal was interrupted before recording `cleanup_failed`.
    CleanupInterrupted,
    /// Once a park or a wake that held the Instance ended: a completion or cleanup the hold refused runs again.
    Hold,
}

/// Looks at ending merged task `task` in the background, once the task lock is free.
pub(crate) async fn schedule(task: i64) {
    spawn(task, Trigger::Unknown).await;
}

/// Completes a ready `auto_merge: off` task in the background, once its task lock is free.
pub(crate) async fn schedule_ready(task: i64) {
    spawn(task, Trigger::Ready).await;
}

/// Schedules ready completion for `task` if it is open, `waiting_for_review`, not held for unsaved work or waiting on
/// a safety wake, and satisfies [`ready_to_complete`]. Answers whether completion was scheduled.
pub(crate) async fn schedule_ready_if_open(task: i64) -> HostResult<bool> {
    let Some(row) = store::get(task)
        .await?
        .filter(|row| row.parent_id.is_none() && row.ended_at.is_none())
    else {
        return Ok(false);
    };
    if tasks::status_of(&row)? != TaskStatus::WaitingForReview
        || workflow::interactive_editing(task).await?
        || store::teardown(task).await?.is_some()
        || crate::teardown::holds(&row).await?
        || !ready_to_complete(&row).await?
    {
        return Ok(false);
    }
    schedule_ready(task).await;
    Ok(true)
}

/// The automatic retry of a completed task's failed cleanup (`crate::retries`): runs cleanup again while the task is
/// still flagged `cleanup_failed` and its claimed retry row still matches `attempts`.
pub(crate) async fn retry_cleanup(task: i64, attempts: u32) {
    spawn(task, Trigger::Cleanup(attempts)).await;
}

/// One node-return cleanup attempt for a completed task whose automatic cleanup budget already ran out (`crate::retries`).
pub(crate) async fn retry_cleanup_once(task: i64) {
    spawn(task, Trigger::CleanupOnce).await;
}

/// [`schedule`], ending a task still at work too when its recorded publication merged into the default branch.
fn spawn(task: i64, trigger: Trigger) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        let pending = crate::park::pending_follow_up().await;
        laravel::task::spawn(async move {
            let _pending = pending;
            if let Err(error) = run(task, trigger).await {
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not complete or clean up the task"
                );
            }
        });
    })
}

/// Wait for a merge notification's admission decision without racing its background job.
#[cfg(test)]
pub(crate) async fn run_for_test(task: i64) -> HostResult<()> {
    run(task, Trigger::Published).await
}

async fn run(task: i64, trigger: Trigger) -> HostResult<()> {
    let host = host().await?;
    // Waits for any start, publication, round step or other end that holds the task; none waits on a node with it.
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let Some(row) = store::get(task)
        .await?
        .filter(|row| row.parent_id.is_none())
    else {
        return Ok(());
    };
    let status = tasks::status_of(&row)?;
    let cleanup_failed = row
        .attention
        .as_ref()
        .is_some_and(|attention| attention.reason == AttentionReason::CleanupFailed);

    // A task already marked `completed` only runs asynchronous cleanup of its remaining Instance.
    if status == TaskStatus::Completed {
        if store::task_instance(task).await?.is_none() {
            return Ok(());
        }
        match trigger {
            Trigger::CleanupInterrupted if !cleanup_failed => {}
            Trigger::Cleanup(claimed)
                if cleanup_failed
                    && crate::retries::get(task, crate::retries::RetryKind::Cleanup)
                        .await?
                        .is_some_and(|retry| {
                            retry.attempts == claimed && retry.last_error.is_none()
                        }) => {}
            Trigger::CleanupOnce
                if cleanup_failed
                    && crate::retries::get(task, crate::retries::RetryKind::Cleanup)
                        .await?
                        .is_none() => {}
            Trigger::Hold => {}
            _ => return Ok(()),
        }
        let worker = Arc::clone(&host);
        host.start_internal_operation_with_input(
            KIND,
            crate::operation_input(task),
            lock,
            Box::pin(async move {
                if trigger == Trigger::CleanupOnce {
                    lifecycle::close_exhausted_cleanup(&worker, task, crate::teardown::Check::Work)
                        .await?;
                } else {
                    lifecycle::close(&worker, task, End::Complete, crate::teardown::Check::Work)
                        .await?;
                }
                Ok(OperationOutput::default())
            }),
        )
        .await?;
        return Ok(());
    }

    if row.ended_at.is_some() || !ready_to_complete(&row).await? {
        return Ok(());
    }
    // A failed cleanup has one automatic retry owner, `crate::retries`: a repeated delivery or tick never bypasses its
    // backoff or budget, also once the budget is spent and only the flag is left.
    if cleanup_failed
        && matches!(
            trigger,
            Trigger::Published | Trigger::Unknown | Trigger::Ready | Trigger::CleanupInterrupted
        )
    {
        return Ok(());
    }
    // Revalidate claimed or exhausted cleanup dispatches under the reacquired task lock: a manual `task:complete`
    // that ran during the handoff window clears the claim or records a fresh retry row and owns the next attempt.
    match trigger {
        Trigger::Cleanup(claimed)
            if !cleanup_failed
                || !crate::retries::get(task, crate::retries::RetryKind::Cleanup)
                    .await?
                    .is_some_and(|retry| {
                        retry.attempts == claimed && retry.last_error.is_none()
                    }) =>
        {
            return Ok(());
        }
        Trigger::CleanupOnce
            if !cleanup_failed
                || crate::retries::get(task, crate::retries::RetryKind::Cleanup)
                    .await?
                    .is_some() =>
        {
            return Ok(());
        }
        Trigger::CleanupInterrupted => return Ok(()),
        _ => {}
    }
    if trigger == Trigger::Ready
        && (status != TaskStatus::WaitingForReview || crate::teardown::holds(&row).await?)
    {
        return Ok(());
    }
    let held = held(task).await?;
    // A task that only waits ends, also one whose merge was held while its agents finished their round. A task still at
    // work ends too when its reviewed publication is what merged into the default branch.
    let cleanup = cleanup_failed
        && matches!(
            trigger,
            Trigger::Cleanup(_) | Trigger::CleanupOnce | Trigger::Hold
        );
    let pending = store::teardown(task).await?.is_some();
    let parked = pending && crate::teardown::queued_parked_completion(&*host, task).await?;
    if status == TaskStatus::WaitingForReview
        || (status.active() && (trigger == Trigger::Published || cleanup || parked))
    {
        // A running wake or an end that still needs a safety wake owns the pending end.
        if !parked && (pending || crate::teardown::defer_completion(&*host, &row).await?) {
            return Ok(());
        }
        let worker = Arc::clone(&host);
        host.start_internal_operation_with_input(
            KIND,
            crate::operation_input(task),
            lock,
            Box::pin(async move {
                if trigger == Trigger::CleanupOnce {
                    lifecycle::close_exhausted_cleanup(&worker, task, crate::teardown::Check::Work)
                        .await?;
                } else {
                    lifecycle::close(&worker, task, End::Complete, crate::teardown::Check::Work)
                        .await?;
                }
                Ok(OperationOutput::default())
            }),
        )
        .await?;
    } else if row.merged_at.is_some() && status.active() && (!held || row.hold().is_none()) {
        // Merged early: the running agents are not stopped silently; the operator decides.
        tasks::transaction(async {
            store::sql(
                "UPDATE tasks SET merge_held_at = COALESCE(merge_held_at, ?2) WHERE id = ?1",
            )?
            .bind(task)
            .bind(store::ts(Utc::now()))
            .statement()
            .await
            .map_err(crate::database_error)?;
            store::flag(
                task,
                AttentionReason::PullRequestMerged,
                Some(HELD),
                Utc::now(),
            )
            .await?;
            workflow::changed(task).await
        })
        .await?;
    }
    Ok(())
}

/// Whether task `task`'s merge came while it was still at work.
async fn held(task: i64) -> HostResult<bool> {
    Ok(
        store::sql("SELECT merge_held_at IS NOT NULL FROM tasks WHERE id = ?1")?
            .bind(task)
            .scalar::<bool>()
            .await
            .map_err(crate::database_error)?
            .unwrap_or(false),
    )
}

async fn ids(query: laravel::db::Query<'_>) -> HostResult<Vec<i64>> {
    query
        .select()
        .await
        .map_err(crate::database_error)?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<laravel::Result<_>>()
        .map_err(crate::database_error)
}
