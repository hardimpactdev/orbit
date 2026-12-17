//! Wakes a task's sleeping task instance before a step that needs it (`task/park-and-wake`). Every step that talks to
//! the task instance (an agent turn, the Project check, a merge round's fetch, the publication's export) asks
//! [`ready`] first, so no step is sent to a sleeping task instance and refused.
//!
//! Nothing waits for a wake while it holds the task lock or the task instance: a step that finds its task instance
//! asleep, or held by another Operation, records that it waits for a wake, leaves itself pending and returns, so its
//! caller releases the task lock. The wake runs as its own internal Operation, `tasks.wake`, which holds only the
//! task's wake key. When the wake ends, it takes the task lock again and resumes the pending step, or flags
//! `wake_failed` and keeps the step for `task:start`.

use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{Host, HostResult, Refusal, task_merge::TaskMergeQueue};

use crate::{
    SLUG,
    model::{AttentionReason, TaskStatus},
    store::{self, Row},
    tasks, workflow,
};

/// The internal Operation that wakes a task's task instance for its waiting steps.
pub(crate) const KIND: &str = "tasks.wake";

/// A step that cannot run until its task instance is awake: the wake was requested, and the step runs again then.
pub(crate) fn waking() -> Refusal {
    Refusal::conflict(
        "tasks.instance_waking",
        "The task instance is asleep and is being woken; the step runs once it is awake.",
    )
}

/// Whether task `task`'s task instance is ready for a step now. Called with the task lock. A task instance that is
/// awake and that no Operation holds is ready, and clears an earlier `wake_failed`. Otherwise this records that the
/// task waits for a wake, starts the wake without the task lock, and answers `false`: the caller leaves its step
/// pending and returns.
pub(crate) async fn ready(host: &dyn Host, task: i64) -> HostResult<bool> {
    match store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
    {
        Some(instance) => ready_instance(host, task, instance).await,
        // The step refuses a task without its task instance as before.
        None => Ok(true),
    }
}

/// [`ready`] for task `task`'s known task instance `instance`.
pub(crate) async fn ready_instance(host: &dyn Host, task: i64, instance: i64) -> HostResult<bool> {
    let Some(facts) = host.instance(instance).await? else {
        // The step refuses a task instance that is gone as before.
        return Ok(true);
    };
    // A sleep still running records `asleep` only when it ends, so an Operation that holds the task instance sends the
    // step to the wake too: the wake waits for that Operation, then wakes the task instance only if it sleeps.
    if facts.power == "awake" && !facts.busy {
        clear_flag(task).await?;
        return Ok(true);
    }
    request(task).await?;
    Ok(false)
}

/// Records that `task` waits for a wake and starts the wake in the background.
async fn request(task: i64) -> HostResult<()> {
    tasks::transaction(async { Ok(store::request_wake(task, Utc::now()).await?) }).await?;
    start(task);
    Ok(())
}

/// Starts the wake of `task`'s requested wake in the background. One wake runs per task at a time; a later start waits
/// for it and then finds nothing left to wake.
pub(crate) fn start(task: i64) {
    laravel::task::spawn(async move {
        if let Err(error) = run(task).await {
            tracing::warn!(
                task,
                code = error.code,
                "The task instance wake did not start"
            );
        }
    });
}

async fn run(task: i64) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(|_| Refusal::new(500, "internal", "The Gateway Host is unavailable."))?
        .into();
    let lock = host.lock(SLUG, &format!("wake:{task}")).await?;
    if !store::wake_requested(task).await? {
        return Ok(());
    }
    let worker = Arc::clone(&host);
    host.start_internal_operation(
        KIND,
        lock,
        Box::pin(async move { wake(&worker, task).await }),
    )
    .await?;
    Ok(())
}

/// The `tasks.wake` Operation: wakes the task instance without the task lock, then takes the lock and resumes the
/// steps that waited, or flags `wake_failed`. An end of a merged task that the wake held off runs once it is over.
async fn wake(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    let woken = wake_and_resume(host, task).await;
    crate::merged::after_hold(task).await?;
    woken
}

async fn wake_and_resume(host: &Arc<dyn Host>, task: i64) -> HostResult<()> {
    let instance = store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id);
    let woken = match instance {
        Some(instance) => host.instance_wake(instance).await,
        None => Ok(()),
    };
    let lock = host.lock(SLUG, &task.to_string()).await?;
    // A cancel or completion that ran meanwhile ended the request with the task.
    if !store::wake_requested(task).await? {
        return Ok(());
    }
    // A merged task that only waits resumes nothing: its end follows the wake.
    let row = tasks::find(task).await?;
    if row.merged_at.is_some() && tasks::status_of(&row)? == TaskStatus::WaitingForReview {
        tasks::transaction(async { Ok(store::clear_wake(task).await?) }).await?;
        return Ok(());
    }
    tasks::transaction(async {
        store::clear_wake(task).await?;
        match &woken {
            Ok(()) => {
                if flagged(&tasks::find(task).await?) {
                    store::clear(task, Utc::now()).await?;
                }
            }
            Err(error) => {
                let message = format!(
                    "The task instance could not be woken: {} Use task:start to retry.",
                    error.message.trim_end()
                );
                store::flag(
                    task,
                    AttentionReason::WakeFailed,
                    Some(&message),
                    Utc::now(),
                )
                .await?;
            }
        }
        workflow::changed(task).await
    })
    .await?;
    if let Err(error) = woken {
        tracing::warn!(task, code = error.code, "Could not wake the task instance");
        return Err(error);
    }
    workflow::resume(host, task).await?;
    let waiting = tasks::status_of(&tasks::find(task).await?)? == TaskStatus::WaitingForReview;
    drop(lock);
    // The resumed steps ran above, a conflict round's included; the merge queue looks at the task's pull request again.
    if waiting
        && let Ok(queue) = laravel::resolve::<dyn TaskMergeQueue>().await
        && let Err(error) = queue.task_published(task).await
    {
        tracing::warn!(
            task,
            code = error.code,
            "The merge queue could not look at the woken task"
        );
    }
    // A wake whose step turned out to have nothing left to do, or that the merge queue did not use, parks again.
    if waiting && let Err(error) = crate::park::consider(host, task).await {
        tracing::warn!(
            task,
            code = error.code,
            "Could not look at parking the woken task"
        );
    }
    Ok(())
}

async fn clear_flag(task: i64) -> HostResult<()> {
    tasks::transaction(async {
        if flagged(&tasks::find(task).await?) {
            store::clear(task, Utc::now()).await?;
            workflow::changed(task).await?;
        }
        Ok(())
    })
    .await
}

/// Whether task `task` waits for `task:start` to wake its task instance again.
pub(crate) fn flagged(task: &Row) -> bool {
    task.attention
        .as_ref()
        .is_some_and(|attention| attention.reason == AttentionReason::WakeFailed)
}
