use orbit_extension::{AcceptedTaskTurn, Host, HostResult, Notice, Refusal};
use orbit_proto::rpc::{TaskTurn, TaskTurnTarget};
use uuid::Uuid;

use crate::{lifecycle::receipt_files, store, tasks};

/// Sends a prompt on the role's existing conversation, or starts its first turn.
/// The caller owns the agent record.
///
/// # Errors
///
/// Refuses when Tasks is disabled, the task lacks an active Instance or Conn cannot accept the prompt.
pub(crate) async fn turn(
    host: &dyn Host,
    task: i64,
    request_id: Uuid,
    target: TaskTurnTarget,
    prompt: String,
) -> HostResult<AcceptedTaskTurn> {
    if !host.extension_enabled(crate::SLUG).await? {
        return Err(Refusal::conflict(
            "extension.disabled",
            "Tasks is disabled.",
        ));
    }
    let task = tasks::find(task).await?;
    let group = match task.parent_id {
        Some(parent) => tasks::find(parent).await?,
        None => task,
    };
    if !tasks::status_of(&group)?.active() {
        return Err(unavailable());
    }
    let instance_id = store::task_instance(group.id)
        .await?
        .and_then(|binding| binding.instance_id)
        .and_then(|id| u64::try_from(id).ok())
        .ok_or_else(unavailable)?;
    let prompt = match &target {
        TaskTurnTarget::Review { commit, .. } => format!(
            "{prompt}\n\nReceipt handoff ID: {request_id}\nRead-only review of {}. Use orbit_review_read and submit the verdict with orbit_review_receipt.",
            commit.as_str()
        ),
        _ => format!("{prompt}\n\n{}", crate::receipt::handoff(request_id)),
    };
    host.task_turn(TaskTurn {
        instance_id,
        request_id,
        target,
        prompt,
        agent_home_files: receipt_files(),
    })
    .await
}

fn unavailable() -> Refusal {
    Refusal::conflict(
        "tasks.instance_unavailable",
        "The task has no active Instance.",
    )
}

/// Tells the node agents that the Instances they host changed, on both transports. A failure is NATS's.
pub(crate) async fn invalidate(host: &dyn Host) -> HostResult<()> {
    let nats = host.nats()?;
    host.notify(None, Notice::Instances).await;
    nats.publish(
        orbit_proto::conn::inventory_changed(host.subject_prefix()),
        axum::body::Bytes::new(),
    )
    .await
    .map_err(|_| {
        Refusal::new(
            503,
            "conn.inventory_unavailable",
            "Could not notify the node agents.",
        )
    })
}

pub(crate) async fn changed(host: &dyn Host) {
    if let Err(error) = invalidate(host).await {
        tracing::warn!(code = error.code, "Conn inventory notification failed");
    }
}
