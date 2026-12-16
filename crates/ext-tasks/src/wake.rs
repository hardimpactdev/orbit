//! Wakes a task's sleeping task instance before a step that needs it (`task/park-and-wake`). Every step that talks to
//! the task instance (an agent turn, the Project check, a merge round's fetch, the publication's export) calls
//! [`ensure`] first, so no step is sent to a sleeping task instance and refused.

use chrono::Utc;
use orbit_extension::{Host, HostResult, Refusal};

use crate::{
    model::AttentionReason,
    store::{self, Row},
    tasks, workflow,
};

/// The refusal of a step whose task instance could not be woken.
pub(crate) const WAKE_FAILED: &str = "tasks.instance_wake_failed";

/// Wakes task `task`'s task instance when it sleeps, and waits until it is ready: the wake succeeded and its Conn Server
/// answers. A task instance that is awake and that no Operation holds gets no wake; one that an Operation holds waits
/// for it, then wakes when it sleeps. The outer result is a Gateway error; the inner one is a wake
/// that failed, after which the task is flagged `wake_failed` with the wake's error. The caller keeps its step, and
/// `task:start` wakes the task instance again and resumes it.
pub(crate) async fn ensure(host: &dyn Host, task: i64) -> HostResult<Result<(), Refusal>> {
    match store::task_instance(task)
        .await?
        .and_then(|binding| binding.instance_id)
    {
        Some(instance) => ensure_instance(host, task, instance).await,
        // The step refuses a task without its task instance as before.
        None => Ok(Ok(())),
    }
}

/// [`ensure`] for task `task`'s known task instance `instance`.
pub(crate) async fn ensure_instance(
    host: &dyn Host,
    task: i64,
    instance: i64,
) -> HostResult<Result<(), Refusal>> {
    let Some(facts) = host.instance(instance).await? else {
        // The step refuses a task instance that is gone as before.
        return Ok(Ok(()));
    };
    // An awake task instance that no Operation holds is ready. One that sleeps, or that an Operation holds (a sleep
    // still running records `asleep` only when it ends), goes through the wake, which waits for that Operation first.
    let ready = facts.power == "awake" && !facts.busy;
    let woken = if ready {
        Ok(())
    } else {
        host.instance_wake(instance).await
    };
    match woken {
        Ok(()) => {
            // A ready task instance clears an earlier `wake_failed`, also one an operator woke by hand.
            tasks::transaction(async {
                if flagged(&tasks::find(task).await?) {
                    store::clear(task, Utc::now()).await?;
                    workflow::changed(task).await?;
                }
                Ok(())
            })
            .await?;
            Ok(Ok(()))
        }
        Err(error) => {
            let message = format!(
                "The task instance could not be woken: {} Use task:start to retry.",
                error.message.trim_end()
            );
            tasks::transaction(async {
                store::flag(
                    task,
                    AttentionReason::WakeFailed,
                    Some(&message),
                    Utc::now(),
                )
                .await?;
                workflow::changed(task).await
            })
            .await?;
            tracing::warn!(task, code = error.code, "Could not wake the task instance");
            Ok(Err(Refusal::new(503, WAKE_FAILED, message)))
        }
    }
}

/// Whether task `task` waits for `task:start` to wake its task instance again.
pub(crate) fn flagged(task: &Row) -> bool {
    task.attention
        .as_ref()
        .is_some_and(|attention| attention.reason == AttentionReason::WakeFailed)
}
