//! Publication of checked candidates. The task lock holds the candidate
//! steady across all three Operations, and a commit the pull request already carries is not published again.

use std::{future::Future, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use orbit_extension::{
    Host, HostResult, OperationOutput, OperationStatus, PublishedPullRequest, Refusal,
    ReviewedPullRequest, TaskPullRequest,
    task_merge::TaskMergeQueue,
    task_publication::{TaskPublicationHook, TaskPublished},
};
use orbit_proto::instance_check::Commit;

use crate::{SLUG, model::AttentionReason, store, tasks, wake, workflow};

const TIMEOUT: Duration = Duration::from_mins(10);

pub(crate) async fn pull_request(task: i64) -> HostResult<Option<TaskPullRequest>> {
    store::sql("SELECT pull_request FROM task_publications WHERE task_id = ?1")?
        .bind(task)
        .scalar::<String>()
        .await
        .map_err(crate::database_error)?
        .map(|text| {
            serde_json::from_str(&text)
                .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))
        })
        .transpose()
}

pub(crate) async fn already_published(task: i64, commit: &Commit) -> HostResult<bool> {
    Ok(pull_request(task)
        .await?
        .is_some_and(|pr| pr.commit == *commit))
}

// The observation handler releases the task lock before any network work starts.
pub(crate) fn schedule(host: Arc<dyn Host>, task: i64) {
    laravel::task::spawn(async move {
        let run = async {
            let lock = host.lock(SLUG, &task.to_string()).await?;
            if host.extension_enabled(SLUG).await? && workflow::should_publish(task).await? {
                let released = release(&host, task).await;
                if released.is_err() {
                    // A failed publication flagged `publish_failed`; park the waiting task to free its slot. The park
                    // counts before the lock goes, so [`crate::park::settled`] covers it for whoever locks the task next.
                    crate::park::schedule(task).await;
                }
                drop(lock);
                released?;
                // Checks can finish before GitHub returns the PR and Tasks records its publication. A failed GitHub read
                // leaves the pull request to the next event or reconciliation tick; the waiting task still parks.
                // On `auto_merge: off`, a ready publication already triggered immediate completion and teardown.
                if !crate::merged::ready_auto_complete(task).await? {
                    if let Ok(queue) = laravel::resolve::<dyn TaskMergeQueue>().await
                        && let Err(error) = queue.task_published(task).await
                    {
                        tracing::warn!(
                            task,
                            code = error.code,
                            "The merge queue could not look at the publication"
                        );
                    }
                    // After the merge queue looked, so a merge round it starts holds the task lock first and nothing parks.
                    crate::park::consider(&host, task).await?;
                }
            }
            Ok::<(), Refusal>(())
        };
        if let Err(error) = run.await {
            tracing::warn!(task, code = error.code, "Task publication failed");
        }
    });
}

/// Follows up a publication retry that `task:start` ran under its own task lock, once that lock is released, as
/// [`schedule`] does: after a publication, the merge queue looks at the pull request again, since a retried head may
/// bring no new GitHub event; then the waiting task may park, whether the retry published or failed again.
pub(crate) async fn follow_up(host: Arc<dyn Host>, task: i64, retried: &HostResult<()>) {
    let published = retried.is_ok();
    let pending = crate::park::pending_follow_up().await;
    laravel::task::spawn(async move {
        let _pending = pending;
        match host.lock(SLUG, &task.to_string()).await {
            Ok(lock) => drop(lock),
            Err(error) => {
                tracing::warn!(
                    task,
                    code = error.code,
                    "Could not follow up the publication retry"
                );
                return;
            }
        }
        if matches!(crate::merged::ready_auto_complete(task).await, Ok(true)) {
            return;
        }
        if published
            && let Ok(queue) = laravel::resolve::<dyn TaskMergeQueue>().await
            && let Err(error) = queue.task_published(task).await
        {
            tracing::warn!(
                task,
                code = error.code,
                "The merge queue could not look at the retried publication"
            );
        }
        if let Err(error) = crate::park::consider(&host, task).await {
            tracing::warn!(
                task,
                code = error.code,
                "Could not look at parking the task"
            );
        }
    });
}

/// Releases the approved commit while the caller owns the task lock.
pub(crate) async fn release(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    // A merged pull request is the task's result: nothing more is published to its branch, and the task, which only
    // waits now, ends (`crate::merged`).
    let group = tasks::find(task).await?;
    if group.merged_at.is_some() {
        crate::merged::schedule(task).await;
        return Ok(());
    }
    if group.objectives.is_none() {
        return Ok(());
    }
    let Some(mut review) = workflow::publication(task).await? else {
        return Ok(());
    };
    let previous = pull_request(task).await?;
    let update_draft_body = previous
        .as_ref()
        .is_some_and(|pr| pr.commit == review.commit);
    if update_draft_body && !review.draft {
        return Ok(());
    }
    if update_draft_body {
        review.pull_request = previous.map(|pull| pull.number);
        tasks::transaction(async { mark_release_started(task, Utc::now()).await }).await?;
        let result = ready(host, task, review).await;
        return conclude(host, task, ReadyUpdate::Draft, result).await;
    }
    // A release starts only on an awake task instance; nothing counts as published meanwhile. The end of the wake
    // starts a publication that should publish.
    if !wake::ready(&**host, task).await? {
        return Err(wake::waking());
    }
    // Recorded before the first step, so a release that fails or ends without a known outcome still counts as started.
    tasks::transaction(async { mark_release_started(task, Utc::now()).await }).await?;
    let ready = if review.draft {
        ReadyUpdate::Draft
    } else {
        ReadyUpdate::Ready
    };
    let result = publish(host, task, review).await;
    conclude(host, task, ready, result).await
}

/// Finishes a publication whose push already reached the task's branch, while the caller owns the task lock: the pull
/// request that `review` names gets its text before the commit counts as published. Nothing is pushed, and the task
/// instance may sleep. `restore` is the recorded pull request when it must go back to draft first.
pub(crate) async fn finish_pushed(
    host: &Arc<dyn Host>,
    task: i64,
    review: ReviewedPullRequest,
    restore: Option<TaskPullRequest>,
) -> HostResult<()> {
    let readiness = if review.draft {
        ReadyUpdate::Draft
    } else {
        ReadyUpdate::Ready
    };
    let result = async {
        if let Some(recorded) = restore {
            restore_draft(task, recorded, &review.commit).await?;
        }
        ready(host, task, review).await
    }
    .await;
    conclude(host, task, readiness, result).await
}

/// Records what a publication came to: the published commit, or the `publish_failed` flag. Then the task goes on.
async fn conclude(
    host: &Arc<dyn Host>,
    task: i64,
    ready: ReadyUpdate,
    result: HostResult<PublishedPullRequest>,
) -> HostResult<()> {
    let conflict_round = workflow::conflict_view(task)
        .await?
        .is_some_and(|view| view.round.is_some());
    tasks::transaction(async {
        workflow::record_publish(task, None).await?;
        match &result {
            Ok(pull) => {
                published_with(task, &pull.pull_request, ready).await?;
                crate::retries::done(task, crate::retries::RetryKind::Publish).await?;
            }
            Err(error) => {
                let message = if conflict_round {
                    format!("{} {}", error.message, workflow::PUBLISH_CONFLICT_RETRY)
                } else {
                    error.message.clone()
                };
                store::flag(
                    task,
                    AttentionReason::PublishFailed,
                    Some(&message),
                    Utc::now(),
                )
                .await?;
                // An automatic publication retries on its own; a conflict round's waits for task:resolve-conflicts.
                if !conflict_round
                    && workflow::publication_retry(&tasks::find(task).await?).await?
                    && workflow::should_publish(task).await?
                {
                    crate::retries::record(
                        task,
                        crate::retries::RetryKind::Publish,
                        &error.message,
                        None,
                    )
                    .await?;
                }
            }
        }
        workflow::changed(task).await
    })
    .await?;
    // Only now has the publication committed; a rolled-back one returned above and announces nothing.
    let published = result?;
    announce(task, &published).await;
    tasks::transaction(workflow::gate::next_feedback(task)).await?;
    workflow::dispatch_with_host(host, task).await?;
    if matches!(ready, ReadyUpdate::Ready)
        && let Some(row) = store::get(task).await?
        && row.ended_at.is_none()
        && tasks::status_of(&row)? == crate::model::TaskStatus::WaitingForReview
        && !crate::maintenance::settings::auto_merge(row.project_id).await?
    {
        crate::merged::schedule_ready(task).await;
    }
    Ok(())
}

/// Records that the task's pull request moved to a head Orbit did not push, in the caller's transaction, once its
/// approval was carried there. It clears no flag and ends no round.
pub(crate) async fn moved(task: i64, pull: &TaskPullRequest) -> HostResult<()> {
    record(task, pull, ReadyUpdate::Preserve, Utc::now()).await
}

/// Tells the bound [`TaskPublicationHook`], if any, about a committed publication. It returns at once and cannot fail
/// the publication; a pull request whose repository GitHub did not name is not announced.
pub(crate) async fn announce(task: i64, published: &PublishedPullRequest) {
    let Some(repository_id) = published.repository_id else {
        return;
    };
    if let Ok(hook) = laravel::resolve::<dyn TaskPublicationHook>().await {
        hook.published(TaskPublished {
            task,
            repository_id,
            pull_request: published.pull_request.number,
            head: published.pull_request.commit.clone(),
        });
    }
}

/// Records a ready pull request that now has the approved commit, in the caller's transaction: the publication, a
/// cleared flag and, for a conflict round, the round's end.
#[cfg(test)]
pub(crate) async fn published(task: i64, pull: &TaskPullRequest) -> HostResult<()> {
    published_with(task, pull, ReadyUpdate::Ready).await
}

/// [`published`], distinguishing a ready pull request from a draft pull request.
async fn published_with(task: i64, pull: &TaskPullRequest, ready: ReadyUpdate) -> HostResult<()> {
    record(task, pull, ready, Utc::now()).await?;
    store::clear(task, Utc::now()).await?;
    workflow::published(task, &pull.commit).await
}

async fn mark_release_started(task: i64, now: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "UPDATE tasks SET release_started_at = coalesce(release_started_at, ?2) WHERE id = ?1",
    )?
    .bind(task)
    .bind(store::ts(now))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Whether Orbit ever began to publish the task: a recorded pull request, a release that started (even one that failed
/// or never reported), or a recorded merge.
pub(crate) async fn started(task: i64) -> HostResult<bool> {
    Ok(store::sql(
        "SELECT release_started_at IS NOT NULL OR merged_at IS NOT NULL
             OR EXISTS (SELECT 1 FROM task_publications WHERE task_id = tasks.id)
         FROM tasks WHERE id = ?1",
    )?
    .bind(task)
    .scalar::<bool>()
    .await
    .map_err(crate::database_error)?
    .unwrap_or(false))
}

#[derive(Clone, Copy)]
enum ReadyUpdate {
    Ready,
    Draft,
    Preserve,
}

/// Stores the published pull request. A new commit on the same pull request keeps the time it was first published.
async fn record(
    task: i64,
    pull: &TaskPullRequest,
    ready: ReadyUpdate,
    now: DateTime<Utc>,
) -> HostResult<()> {
    let previous_commit = pull_request(task).await?.map(|prior| prior.commit);
    let text = serde_json::to_string(pull)
        .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
    let now_ts = store::ts(now);
    let ready_at = matches!(ready, ReadyUpdate::Ready).then(|| now_ts.clone());
    let statement = match ready {
        ReadyUpdate::Ready => {
            "INSERT INTO task_publications (task_id, pull_request, published_at, pr_ready_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (task_id) DO UPDATE SET
                 published_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN task_publications.published_at ELSE excluded.published_at END,
                 pr_ready_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN COALESCE(task_publications.pr_ready_at, excluded.pr_ready_at)
                     ELSE excluded.pr_ready_at END,
                 pr_enqueued_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN task_publications.pr_enqueued_at ELSE NULL END,
                 pull_request = excluded.pull_request"
        }
        ReadyUpdate::Draft => {
            "INSERT INTO task_publications (task_id, pull_request, published_at, pr_ready_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (task_id) DO UPDATE SET
                 published_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN task_publications.published_at ELSE excluded.published_at END,
                 pr_ready_at = NULL,
                 pr_enqueued_at = NULL,
                 pull_request = excluded.pull_request"
        }
        ReadyUpdate::Preserve => {
            "INSERT INTO task_publications (task_id, pull_request, published_at, pr_ready_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (task_id) DO UPDATE SET
                 published_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN task_publications.published_at ELSE excluded.published_at END,
                 pr_ready_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN task_publications.pr_ready_at ELSE NULL END,
                 pr_enqueued_at = CASE
                     WHEN json_extract(task_publications.pull_request, '$.number')
                        = json_extract(excluded.pull_request, '$.number')
                     THEN task_publications.pr_enqueued_at ELSE NULL END,
                 pull_request = excluded.pull_request"
        }
    };
    store::sql(statement)?
        .bind(task)
        .bind(text)
        .bind(now_ts)
        .bind(ready_at)
        .statement()
        .await
        .map_err(crate::database_error)?;
    if previous_commit.as_ref() != Some(&pull.commit) {
        store::clear_admission_refusal(task).await?;
    }
    append_revision(task, pull, now).await
}

/// Records the latest time Orbit marked the task's published pull request ready for review,
/// clearing any stale queue admission time from an earlier evicted cycle.
pub(crate) async fn record_ready(task: i64, now: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "UPDATE task_publications SET pr_ready_at = ?2, pr_enqueued_at = NULL WHERE task_id = ?1",
    )?
    .bind(task)
    .bind(store::ts(now))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Records that the task's published pull request is ready if no ready time was recorded yet.
pub(crate) async fn record_ready_if_missing(task: i64, now: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "UPDATE task_publications SET pr_ready_at = COALESCE(pr_ready_at, ?2) WHERE task_id = ?1",
    )?
    .bind(task)
    .bind(store::ts(now))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Whether the task has a recorded ready (non-draft) pull request publication and no unready managed draft.
pub(crate) async fn ready_publication(task: i64) -> HostResult<bool> {
    let recorded =
        store::sql("SELECT pr_ready_at IS NOT NULL FROM task_publications WHERE task_id = ?1")?
            .bind(task)
            .scalar::<bool>()
            .await
            .map_err(crate::database_error)?
            .unwrap_or(false);
    if !recorded {
        return Ok(false);
    }
    Ok(workflow::draft(task).await?.is_none_or(|d| d.ready))
}

/// Records that Orbit just put the task's published pull request in the merge queue: a new admission, which replaces
/// the time of an earlier one.
pub(crate) async fn record_enqueued(task: i64, now: DateTime<Utc>) -> HostResult<()> {
    store::sql("UPDATE task_publications SET pr_enqueued_at = ?2 WHERE task_id = ?1")?
        .bind(task)
        .bind(store::ts(now))
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// Records that the task's published pull request was found in the merge queue. A recorded admission keeps its time,
/// however often the queued pull request is read; without one, someone queued it on GitHub since the last read.
pub(crate) async fn record_queued(task: i64, now: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "UPDATE task_publications SET pr_enqueued_at = ?2 WHERE task_id = ?1 AND pr_enqueued_at IS NULL",
    )?
    .bind(task)
    .bind(store::ts(now))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// When the task's published pull request was last admitted to the merge queue, as stored.
pub(crate) async fn admitted(task: i64) -> HostResult<Option<String>> {
    Ok(
        store::sql("SELECT pr_enqueued_at FROM task_publications WHERE task_id = ?1")?
            .bind(task)
            .scalar::<Option<String>>()
            .await
            .map_err(crate::database_error)?
            .flatten(),
    )
}

/// Ends the admission `admitted` of the task's published pull request, which left the merge queue without merging. An
/// admission recorded since stays.
pub(crate) async fn end_admission(task: i64, admitted: &str) -> HostResult<()> {
    store::sql(
        "UPDATE task_publications SET pr_enqueued_at = NULL WHERE task_id = ?1 AND pr_enqueued_at = ?2",
    )?
    .bind(task)
    .bind(admitted)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Appends the published revision to `task_published_revisions` with its own time, unless it is the task's latest
/// revision already: a publication recorded again for the same commit and pull request is one revision.
async fn append_revision(task: i64, pull: &TaskPullRequest, now: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
         SELECT ?1, ?2, ?3, ?4, ?5
         WHERE NOT EXISTS (
             SELECT 1 FROM (
                 SELECT commit_sha, pr_number FROM task_published_revisions
                 WHERE task_id = ?1 ORDER BY id DESC LIMIT 1
             ) latest
             WHERE lower(latest.commit_sha) = lower(?2) AND latest.pr_number = ?3
         )",
    )?
    .bind(task)
    .bind(pull.commit.as_str().to_owned())
    .bind(i64::try_from(pull.number).unwrap_or(i64::MAX))
    .bind(pull.url.clone())
    .bind(store::ts(now))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

pub(crate) async fn restore_draft(
    task: i64,
    previous: TaskPullRequest,
    next: &Commit,
) -> HostResult<()> {
    laravel::resolve::<dyn TaskMergeQueue>()
        .await
        .map_err(crate::database_error)?
        .restore_draft(task, previous, next.clone())
        .await
}

async fn publish(
    host: &Arc<dyn Host>,
    task: i64,
    mut review: ReviewedPullRequest,
) -> HostResult<PublishedPullRequest> {
    // A revision goes to the pull request the task already published, never to a new one.
    let previous = pull_request(task).await?;
    review.pull_request = previous.as_ref().map(|pull| pull.number);
    let expected_head = previous.as_ref().map(|pull| pull.commit.clone());
    let instance = instance(task).await?;

    let worker = Arc::clone(host);
    let commit = review.commit.clone();
    let bundle = step(host, task, "tasks.sync", async move {
        worker.export_task_branch(instance, commit).await
    })
    .await?;

    if review.draft
        && let Some(previous) = previous
    {
        restore_draft(task, previous, &review.commit).await?;
    }
    let worker = Arc::clone(host);
    let commit = review.commit.clone();
    step(host, task, "tasks.publish", async move {
        worker
            .push_task_branch(instance, commit, expected_head, bundle)
            .await
    })
    .await?;
    ready(host, task, review).await
}

/// Opens the task's pull request for `review`, or updates the text of the one it names.
async fn ready(
    host: &Arc<dyn Host>,
    task: i64,
    review: ReviewedPullRequest,
) -> HostResult<PublishedPullRequest> {
    let instance = instance(task).await?;
    let worker = Arc::clone(host);
    step(host, task, "tasks.pr_ready", async move {
        worker.ready_task_pull_request(instance, review).await
    })
    .await
}

async fn instance(task: i64) -> HostResult<i64> {
    store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
        .ok_or_else(|| {
            Refusal::conflict(
                "tasks.instance_unavailable",
                "The task has no active Instance.",
            )
        })
}

async fn step<T: Send + 'static>(
    host: &Arc<dyn Host>,
    task: i64,
    kind: &'static str,
    job: impl Future<Output = HostResult<T>> + Send + 'static,
) -> HostResult<T> {
    let lock = host.try_lock(SLUG, &format!("{kind}:{task}"))?;
    let (send, receive) = tokio::sync::oneshot::channel();
    let operation = host
        .start_internal_operation_with_input(
            kind,
            crate::operation_input(task),
            lock,
            Box::pin(async move {
                let result = job.await;
                let status = result
                    .as_ref()
                    .map(|_| OperationOutput::default())
                    .map_err(Clone::clone);
                let _ = send.send(result);
                status
            }),
        )
        .await?;
    workflow::record_publish(task, Some(operation.id)).await?;
    let settled = host.wait_operation(operation.id, TIMEOUT).await?;
    match receive.await {
        Ok(result) if settled.status == OperationStatus::Succeeded || result.is_err() => result,
        _ => Err(Refusal::conflict(
            "tasks.publish_failed",
            format!("{kind} did not finish."),
        )),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use laravel::Application;

    use super::*;

    fn pull(number: u64, commit: char) -> TaskPullRequest {
        TaskPullRequest {
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            commit: Commit::parse(&commit.to_string().repeat(40)).unwrap(),
        }
    }

    async fn published_at(task: i64) -> Option<String> {
        store::sql("SELECT published_at FROM task_publications WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .scalar::<String>()
            .await
            .unwrap()
    }

    #[laravel::test(app = crate::tests::app)]
    async fn a_publication_keeps_its_first_time_until_another_pull_request_replaces_it(
        _app: Application,
    ) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let first = Utc::now();
        let task = store::insert(
            &store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "t",
                brief: "b",
                status: "backlog",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            first,
        )
        .await
        .unwrap();

        record(task, &pull(7, 'a'), ReadyUpdate::Preserve, first)
            .await
            .unwrap();
        assert_eq!(published_at(task).await, Some(store::ts(first)));

        let ready_first = first + TimeDelta::minutes(5);
        let ready_later = first + TimeDelta::minutes(10);
        let enq_first = first + TimeDelta::minutes(15);
        let enq_later = first + TimeDelta::minutes(20);
        record_ready(task, ready_first).await.unwrap();
        record_enqueued(task, enq_first).await.unwrap();
        // A later ready (e.g. after an evicted repair cycle) updates ready and clears stale enqueue.
        record_ready(task, ready_later).await.unwrap();
        let after_redraft = store::sql(
            "SELECT pr_ready_at, pr_enqueued_at FROM task_publications WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .select_one()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            after_redraft.try_get::<Option<String>>(0).unwrap(),
            Some(store::ts(ready_later))
        );
        assert_eq!(after_redraft.try_get::<Option<String>>(1).unwrap(), None);

        record_enqueued(task, enq_later).await.unwrap();
        let times = store::sql(
            "SELECT pr_ready_at, pr_enqueued_at FROM task_publications WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .select_one()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            times.try_get::<Option<String>>(0).unwrap(),
            Some(store::ts(ready_later))
        );
        assert_eq!(
            times.try_get::<Option<String>>(1).unwrap(),
            Some(store::ts(enq_later))
        );

        // Reading the queued pull request again keeps its admission. After it left the queue, the next read of it
        // queued is someone else's new admission.
        let read = first + TimeDelta::minutes(30);
        record_queued(task, read).await.unwrap();
        assert_eq!(admitted(task).await.unwrap(), Some(store::ts(enq_later)));
        // Only the admission that ended goes, never one recorded since.
        end_admission(task, &store::ts(enq_first)).await.unwrap();
        assert_eq!(admitted(task).await.unwrap(), Some(store::ts(enq_later)));
        end_admission(task, &store::ts(enq_later)).await.unwrap();
        assert_eq!(admitted(task).await.unwrap(), None);
        record_queued(task, read).await.unwrap();
        assert_eq!(admitted(task).await.unwrap(), Some(store::ts(read)));

        record(
            task,
            &pull(7, 'b'),
            ReadyUpdate::Preserve,
            first + TimeDelta::hours(1),
        )
        .await
        .unwrap();
        assert_eq!(published_at(task).await, Some(store::ts(first)));
        let stored = pull_request(task).await.unwrap().unwrap();
        assert_eq!((stored.number, stored.commit), (7, pull(7, 'b').commit));

        let later = first + TimeDelta::hours(2);
        record(task, &pull(8, 'c'), ReadyUpdate::Preserve, later)
            .await
            .unwrap();
        assert_eq!(published_at(task).await, Some(store::ts(later)));
        let reset = store::sql(
            "SELECT pr_ready_at, pr_enqueued_at FROM task_publications WHERE task_id = ?1",
        )
        .unwrap()
        .bind(task)
        .select_one()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reset.try_get::<Option<String>>(0).unwrap(), None);
        assert_eq!(reset.try_get::<Option<String>>(1).unwrap(), None);
    }

    async fn revisions(task: i64) -> Vec<(String, i64, String)> {
        store::sql(
            "SELECT commit_sha, pr_number, published_at FROM task_published_revisions
             WHERE task_id = ?1 ORDER BY id",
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

    async fn project_and_task(status: &str) -> i64 {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        store::insert(
            &store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "t",
                brief: "b",
                status,
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
    }

    /// Every published revision is kept in order with its own time: the first publication, a correction round and a
    /// conflict round on the same pull request (both record through [`published`]), while `task_publications` keeps
    /// only the latest. A retry of the same commit is one revision.
    #[laravel::test(app = crate::tests::app)]
    async fn every_published_revision_is_kept_with_its_own_time(_app: Application) {
        let task = project_and_task("waiting_for_review").await;
        let first = Utc::now();
        let correction = first + TimeDelta::hours(1);
        let conflict = first + TimeDelta::hours(2);
        record(task, &pull(7, 'a'), ReadyUpdate::Preserve, first)
            .await
            .unwrap();
        record(
            task,
            &pull(7, 'a'),
            ReadyUpdate::Preserve,
            first + TimeDelta::minutes(5),
        )
        .await
        .unwrap();
        record(task, &pull(7, 'b'), ReadyUpdate::Preserve, correction)
            .await
            .unwrap();
        tasks::transaction(async { published(task, &pull(7, 'c')).await })
            .await
            .unwrap();
        // A retry after the conflict round publishes nothing new.
        record(task, &pull(7, 'c'), ReadyUpdate::Preserve, conflict)
            .await
            .unwrap();

        let kept = revisions(task).await;
        let commits: Vec<_> = kept.iter().map(|(c, n, _)| (c.clone(), *n)).collect();
        assert_eq!(
            commits,
            [
                ("a".repeat(40), 7),
                ("b".repeat(40), 7),
                ("c".repeat(40), 7)
            ]
        );
        assert_eq!(kept[0].2, store::ts(first));
        assert_eq!(kept[1].2, store::ts(correction));
        assert_ne!(kept[2].2, kept[1].2);
        // `task_publications` is unchanged in shape: the latest pull request, its first time.
        assert_eq!(published_at(task).await, Some(store::ts(first)));
        assert_eq!(
            pull_request(task).await.unwrap().unwrap().commit,
            pull(7, 'c').commit
        );
        // Going back to an earlier commit is a new revision too.
        record(task, &pull(7, 'a'), ReadyUpdate::Preserve, conflict)
            .await
            .unwrap();
        assert_eq!(revisions(task).await.len(), 4);
    }

    /// The migration backfills each recorded publication as its task's one (latest) revision, a legacy one without a
    /// publication time at the task's last update.
    #[laravel::test(app = crate::tests::app)]
    async fn the_revision_log_backfills_every_publication(_app: Application) {
        let database = laravel::db::default_connection().unwrap();
        let task = project_and_task("waiting_for_review").await;
        let legacy = store::insert(
            &store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "legacy",
                brief: "b",
                status: "completed",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let first = Utc::now() - TimeDelta::days(1);
        record(task, &pull(7, 'a'), ReadyUpdate::Preserve, first)
            .await
            .unwrap();
        record(
            task,
            &pull(7, 'b'),
            ReadyUpdate::Preserve,
            first + TimeDelta::hours(1),
        )
        .await
        .unwrap();
        store::sql(
            "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, NULL)",
        )
        .unwrap()
        .bind(legacy)
        .bind(serde_json::to_string(&pull(9, 'd')).unwrap())
        .statement()
        .await
        .unwrap();
        let updated: String = store::sql("SELECT updated_at FROM tasks WHERE id = ?1")
            .unwrap()
            .bind(legacy)
            .scalar()
            .await
            .unwrap()
            .unwrap();

        database
            .query("DROP TABLE task_published_revisions")
            .statement()
            .await
            .unwrap();
        for statement in crate::published_revisions_migration::STATEMENTS {
            database.query(statement).statement().await.unwrap();
        }

        // Only the latest overwritten revision survives, at the publication's own (first) time.
        assert_eq!(
            revisions(task).await,
            [("b".repeat(40), 7, store::ts(first))]
        );
        assert_eq!(revisions(legacy).await, [("d".repeat(40), 9, updated)]);
        // The next publication appends revision 2, and a retry of the backfilled one appends nothing.
        record(task, &pull(7, 'b'), ReadyUpdate::Preserve, Utc::now())
            .await
            .unwrap();
        record(task, &pull(7, 'e'), ReadyUpdate::Preserve, Utc::now())
            .await
            .unwrap();
        assert_eq!(revisions(task).await.len(), 2);
    }

    /// A broadcast (`task:show` without a reader) and a list row never carry `delivery_revisions`.
    #[laravel::test(app = crate::tests::app)]
    async fn broadcasts_and_list_rows_omit_delivery_revisions(_app: Application) {
        let task = project_and_task("waiting_for_review").await;
        record(task, &pull(7, 'a'), ReadyUpdate::Preserve, Utc::now())
            .await
            .unwrap();
        let shown = tasks::show(task).await.unwrap();
        assert!(shown.get("delivery_revisions").is_none(), "{shown}");
        assert!(shown.get("evidence").is_none(), "{shown}");
    }

    /// The forward migration drops the publish modes and keeps every recorded publication as it was.
    #[laravel::test(app = crate::tests::app)]
    async fn dropping_the_publish_modes_keeps_every_publication(_app: Application) {
        let database = laravel::db::default_connection().unwrap();
        database
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let now = Utc::now();
        let task = store::insert(
            &store::New {
                parent: None,
                objectives: None,
                project_id: 1,
                title: "t",
                brief: "b",
                status: "waiting_for_review",
                issue: None,
                runner: None,
                mode: None,
                owner: None,
                ready_at: None,
            },
            now,
        )
        .await
        .unwrap();
        record(task, &pull(7, 'a'), ReadyUpdate::Preserve, now)
            .await
            .unwrap();
        // The schema as the earlier chain left it, with a mode on the task and its Project.
        for statement in [
            "CREATE TABLE task_project_publish_modes (
                project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
                mode TEXT NOT NULL
            )",
            "INSERT INTO task_project_publish_modes (project_id, mode) VALUES (1, 'review_before_pr')",
            "ALTER TABLE tasks ADD COLUMN pr_mode TEXT",
            "UPDATE tasks SET pr_mode = 'pr_when_done'",
        ] {
            database.query(statement).statement().await.unwrap();
        }

        for statement in crate::publish_modes_migration::STATEMENTS {
            database.query(statement).statement().await.unwrap();
        }

        let stored = pull_request(task).await.unwrap().unwrap();
        assert_eq!((stored.number, stored.commit), (7, pull(7, 'a').commit));
        assert_eq!(published_at(task).await, Some(store::ts(now)));
        assert_eq!(tasks::find(task).await.unwrap().id, task);
        let left: i64 = store::sql(
            "SELECT (SELECT count(*) FROM sqlite_master WHERE name = 'task_project_publish_modes')
                 + (SELECT count(*) FROM pragma_table_info('tasks') WHERE name = 'pr_mode')",
        )
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(left, 0);
    }
}
