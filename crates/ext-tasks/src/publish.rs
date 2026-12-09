//! Receipt-gated publication. The task lock holds the approval steady across all three Operations.

use std::{future::Future, sync::Arc, time::Duration};

use chrono::Utc;
use orbit_extension::{
    Host, HostResult, OperationStatus, Refusal, ReviewedPullRequest, TaskPullRequest,
    task_merge::TaskMergeQueue,
};
use orbit_proto::instance_check::Commit;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{SLUG, model::AttentionReason, store, tasks, workflow};

pub(crate) const PROJECT_SETTING: &str = "task_pr_mode";
const TIMEOUT: Duration = Duration::from_mins(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    ReviewBeforePr,
    PrWhenDone,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReviewBeforePr => "review_before_pr",
            Self::PrWhenDone => "pr_when_done",
        }
    }
}

fn stored_mode(text: &str) -> HostResult<Mode> {
    match text {
        "review_before_pr" => Ok(Mode::ReviewBeforePr),
        "pr_when_done" => Ok(Mode::PrWhenDone),
        _ => Err(Refusal::new(
            500,
            "tasks.publish_mode_invalid",
            "The configured task publish mode is invalid.",
        )),
    }
}

pub(crate) fn parse_mode(value: &Value) -> Result<Option<Mode>, &'static str> {
    serde_json::from_value(value.clone())
        .map_err(|_| "must be review_before_pr, pr_when_done, or null")
}

pub(crate) async fn project_mode(project: i64) -> HostResult<Option<Mode>> {
    store::sql("SELECT mode FROM task_project_publish_modes WHERE project_id = ?1")?
        .bind(project)
        .scalar::<String>()
        .await
        .map_err(crate::database_error)?
        .as_deref()
        .map(stored_mode)
        .transpose()
}

pub(crate) async fn set_project_mode(project: i64, value: &Value) -> HostResult<()> {
    let mode = parse_mode(value).map_err(crate::validation)?;
    if let Some(mode) = mode {
        store::sql(
            "INSERT INTO task_project_publish_modes (project_id, mode) VALUES (?1, ?2)
                    ON CONFLICT (project_id) DO UPDATE SET mode = excluded.mode",
        )?
        .bind(project)
        .bind(mode.as_str())
        .statement()
        .await
        .map_err(crate::database_error)?;
    } else {
        store::sql("DELETE FROM task_project_publish_modes WHERE project_id = ?1")?
            .bind(project)
            .statement()
            .await
            .map_err(crate::database_error)?;
    }
    Ok(())
}

pub(crate) async fn mode(task: &store::Row) -> HostResult<Mode> {
    if let Some(mode) = &task.pr_mode {
        return stored_mode(mode);
    }
    if let Some(mode) = project_mode(task.project_id).await? {
        return Ok(mode);
    }
    std::env::var("ORBIT_TASKS_PR_MODE")
        .ok()
        .as_deref()
        .map(stored_mode)
        .transpose()
        .map(Option::unwrap_or_default)
}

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
                release(&host, task).await?;
                drop(lock);
                // Checks can finish before GitHub returns the PR and Tasks records its publication.
                if let Ok(queue) = laravel::resolve::<dyn TaskMergeQueue>().await {
                    queue.task_published(task).await?;
                }
            }
            Ok::<(), Refusal>(())
        };
        if let Err(error) = run.await {
            tracing::warn!(task, code = error.code, "Task publication failed");
        }
    });
}

/// Releases the approved commit while the caller owns the task lock.
pub(crate) async fn release(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    let Some(review) = workflow::approved_review(task).await? else {
        return Ok(());
    };
    if already_published(task, &review.commit).await? {
        return Ok(());
    }
    let result = publish(host, task, review).await;
    tasks::transaction(async || {
        workflow::record_publish(task, None).await?;
        match &result {
            Ok(pull) => {
                let text = serde_json::to_string(pull)
                    .map_err(|error| crate::database_error(laravel::Error::msg(error.to_string())))?;
                store::sql("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, ?2)
                            ON CONFLICT (task_id) DO UPDATE SET pull_request = excluded.pull_request")?
                    .bind(task).bind(text).statement().await.map_err(crate::database_error)?;
                store::clear(task, Utc::now()).await?;
            }
            Err(error) => {
                store::flag(task, AttentionReason::PublishFailed, Some(&error.message), Utc::now()).await?;
            }
        }
        workflow::changed(task).await
    }).await?;
    result.map(|_| ())
}

async fn publish(
    host: &Arc<dyn Host>,
    task: i64,
    review: ReviewedPullRequest,
) -> HostResult<TaskPullRequest> {
    let instance = store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
        .ok_or_else(|| {
            Refusal::conflict(
                "tasks.instance_unavailable",
                "The task has no active Instance.",
            )
        })?;

    let worker = Arc::clone(host);
    let commit = review.commit.clone();
    let bundle = step(host, task, "tasks.sync", async move {
        worker.export_task_branch(instance, commit).await
    })
    .await?;

    let worker = Arc::clone(host);
    let commit = review.commit.clone();
    step(host, task, "tasks.publish", async move {
        worker.push_task_branch(instance, commit, bundle).await
    })
    .await?;

    let worker = Arc::clone(host);
    step(host, task, "tasks.pr_ready", async move {
        worker.ready_task_pull_request(instance, review).await
    })
    .await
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
        .start_internal_operation(
            kind,
            lock,
            Box::pin(async move {
                let result = job.await;
                let status = result.as_ref().map(|_| ()).map_err(Clone::clone);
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
