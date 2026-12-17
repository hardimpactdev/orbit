//! Puts a task's task instance to sleep once the task only waits on its open pull request (`task/park-and-wake`), so
//! a waiting task holds no task slot: core counts only awake task instances against a node's `task_slots`, and the
//! sleep's power change wakes the start queue.
//!
//! Nothing polls and no timer runs. The extension looks at parking after each step that can leave a task only
//! waiting: a publication or republication that ends ([`crate::publish::schedule`]), the end of a wake
//! ([`crate::wake`]), a merge round refused because its base was already tried, and once per open task at Gateway
//! start. A step that is still running ends at one of these.
//!
//! The sleep is core's freeze-only `instance.sleep`: the container is frozen or keeps running, never stopped, so the
//! agents' Conn threads survive for the next round. A sleep that does not happen (the memory does not fit in swap, an
//! Operation holds the task instance, the node is offline or its agent lacks the freeze-only sleep) leaves the task
//! awake on its slot and unflagged; the next of those steps tries again.

use std::{sync::Arc, time::Duration};

use orbit_extension::{Host, HostResult, OperationStatus};

use crate::{
    SLUG,
    model::TaskStatus,
    store::{self, Row},
    tasks, workflow,
};

/// Looks at parking task `task` in the background, after the caller's task lock is released.
pub(crate) fn schedule(task: i64) {
    laravel::task::spawn(async move {
        let host: Arc<dyn Host> = match laravel::resolve::<dyn Host>().await {
            Ok(host) => host.into(),
            Err(_) => return,
        };
        if let Err(error) = consider(&host, task).await {
            tracing::warn!(
                task,
                code = error.code,
                "Could not look at parking the task"
            );
        }
    });
}

/// How long a park waits for its sleep Operation without the task lock: core's answer timeout for a power order, and a
/// little more.
const SLEEP_WAIT: Duration = Duration::from_secs(6 * 60 + 30);

/// When task `task` only waits, puts its task instance to sleep. Under the task lock it checks the task and starts the
/// sleep Operation, which holds the task instance from then on; then it lets go of the task lock and waits for the
/// sleep without it, as no step waits on a node while it holds a task. A step that comes meanwhile finds the task
/// instance held and goes through the wake (`tasks.wake` waits for the sleep, then wakes it). Answers whether it parked.
/// Errors are the Gateway database's only: a sleep that does not happen changes nothing.
pub(crate) async fn consider(host: &Arc<dyn Host>, task: i64) -> HostResult<bool> {
    let lock = host.lock(SLUG, &task.to_string()).await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(false);
    }
    let Some(instance) = parkable(&**host, task).await? else {
        return Ok(false);
    };
    // The last usage reading, while the task instance is awake: completing or cancelling a parked task reads none.
    if let Ok(id) = u64::try_from(instance) {
        workflow::complete(&**host, task, id).await?;
    }
    let sleep = host.instance_sleep_frozen(instance).await;
    drop(lock);
    // The code the sleep refused or failed with, if it did not put the task instance to sleep.
    let refused = match sleep {
        Ok(None) => return Ok(false),
        Ok(Some(operation)) => match host.wait_operation(operation.id, SLEEP_WAIT).await {
            Ok(ended) if ended.status == OperationStatus::Succeeded => None,
            Ok(ended) => Some(
                ended
                    .error_code
                    .unwrap_or_else(|| "instance.sleep_failed".into()),
            ),
            Err(error) => Some(error.code.to_owned()),
        },
        Err(error) => Some(error.code.to_owned()),
    };
    if let Some(code) = refused {
        tracing::info!(
            task,
            instance,
            code,
            "The waiting task's task instance stays awake"
        );
        return Ok(false);
    }
    tasks::transaction(async { workflow::changed(task).await }).await?;
    tracing::info!(task, instance, "Parked the waiting task's task instance");
    Ok(true)
}

/// Task `task`'s awake Linux task instance when the task only waits on its open pull request, read under the task
/// lock; `None` when anything is pending or running, or the task must stay awake.
async fn parkable(host: &dyn Host, task: i64) -> HostResult<Option<i64>> {
    let Some(row) = store::get(task).await? else {
        return Ok(None);
    };
    if !only_waiting(&row)? || merged(task).await? || !workflow::waits_on_pull_request(task).await?
    {
        return Ok(None);
    }
    let Some(binding) = store::task_instance(task).await? else {
        return Ok(None);
    };
    // A macOS task VM cannot sleep and keeps its slot; a requested wake runs or waits for `task:start`.
    if binding.host.is_some() || store::wake_requested(task).await? {
        return Ok(None);
    }
    let Some(instance) = binding.instance_id else {
        return Ok(None);
    };
    let Some(facts) = host.instance(instance).await? else {
        return Ok(None);
    };
    let ready = facts.restricted
        && !facts.production
        && facts.status == "active"
        && facts.power == "awake"
        && !facts.busy;
    Ok(ready.then_some(instance))
}

/// Whether `task` is an automated top-level task that waits for review and is not flagged: a task flagged for any
/// reason (an agent's question, a failed turn, check, publication or wake, the review limit) stays awake for the
/// operator.
fn only_waiting(task: &Row) -> HostResult<bool> {
    Ok(task.parent_id.is_none()
        && task.ended_at.is_none()
        && task.attention.is_none()
        && !task.mode.is_interactive()
        && tasks::status_of(task)? == TaskStatus::WaitingForReview)
}

async fn merged(task: i64) -> HostResult<bool> {
    Ok(
        store::sql("SELECT merged_at IS NOT NULL FROM tasks WHERE id = ?1")?
            .bind(task)
            .scalar::<bool>()
            .await
            .map_err(crate::database_error)?
            .unwrap_or(false),
    )
}
