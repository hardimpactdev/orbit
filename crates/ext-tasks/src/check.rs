//! Project check configuration and the Gateway-owned check Operation.

use std::{sync::Arc, time::Duration};

use orbit_extension::{Host, HostResult, OperationOutput, OperationStatus, Refusal};
use orbit_proto::{instance_check::Checked, rpc};
use serde_json::Value;

use crate::{
    SLUG, publish, store, task_checks, tasks, wake,
    workflow::{self, PendingCheck},
};

pub(crate) const SETTING: &str = "task_check";
const MAX_COMMAND_BYTES: usize = 8192;

pub(crate) async fn command(project: i64) -> store::Result<Option<String>> {
    Ok(
        store::sql("SELECT command FROM task_project_checks WHERE project_id = ?1")?
            .bind(project)
            .scalar::<String>()
            .await?,
    )
}

pub(crate) async fn set_command(project: i64, value: &Value) -> HostResult<()> {
    match value {
        Value::Null => {
            store::sql("DELETE FROM task_project_checks WHERE project_id = ?1")?
                .bind(project)
                .statement()
                .await
                .map_err(crate::database_error)?;
        }
        Value::String(command)
            if !command.trim().is_empty()
                && command.len() <= MAX_COMMAND_BYTES
                && !command.contains('\0') =>
        {
            store::sql(
                "INSERT INTO task_project_checks (project_id, command) VALUES (?1, ?2)
                        ON CONFLICT (project_id) DO UPDATE SET command = excluded.command",
            )?
            .bind(project)
            .bind(command)
            .statement()
            .await
            .map_err(crate::database_error)?;
        }
        _ => {
            return Err(Refusal::new(
                422,
                "validation.failed",
                "Set task_check to a nonblank command of at most 8192 bytes, or null to clear it.",
            ));
        }
    }
    Ok(())
}

/// Called with the task lock. The Operation holds a separate claim while the node runs the check.
pub(crate) fn start(
    host: &Arc<dyn Host>,
    task: i64,
    pending: PendingCheck,
) -> futures::future::BoxFuture<'_, HostResult<()>> {
    Box::pin(async move {
        if let Some(id) = pending.operation
            && host
                .operation(id)
                .await?
                .is_some_and(|op| op.status == OperationStatus::Running)
        {
            return Ok(());
        }
        let group = tasks::find(task).await?;
        let command = command(group.project_id).await?;
        let instance = store::task_instance(task)
            .await?
            .and_then(|binding| binding.instance_id)
            .ok_or_else(|| {
                Refusal::conflict(
                    "tasks.instance_unavailable",
                    "The task has no active Instance.",
                )
            })?;
        // The pending check stays recorded while its task instance wakes; the end of the wake starts it.
        if !wake::ready_instance(&**host, task, instance).await? {
            return Ok(());
        }
        let lock = host.try_lock(SLUG, &format!("check:{task}"))?;
        let worker = Arc::clone(host);
        let unchanged = refusal(task, &pending).await?;
        let run = task_checks::Run {
            kind: task_checks::Kind::of(command.as_deref()),
            refusal: unchanged,
        };
        let PendingCheck {
            handoff_id,
            commit,
            merge_round,
            ..
        } = pending;
        let op = host
            .start_internal_operation_with_input(
                "tasks.check",
                crate::operation_input(task),
                lock,
                Box::pin(async move {
                    let result = if let Some(output) = unchanged {
                        Ok(Checked {
                            exit_code: 1,
                            output: output.into(),
                            report: None,
                        })
                    } else {
                        worker
                            .instance_check(instance, commit.clone(), command, merge_round)
                            .await
                    };
                    if matches!(&result, Err(error) if error.code == rpc::CANCELLED) {
                        return result.map(|_| OperationOutput::default());
                    }
                    workflow::check_finished(&worker, task, handoff_id, commit, run, result)
                        .await?;
                    Ok(OperationOutput::default())
                }),
            )
            .await?;
        workflow::record_check(task, op.id).await
    })
}

/// Why the delivery is refused without running the check: it names a commit that cannot have changed.
pub(crate) async fn refusal(task: i64, pending: &PendingCheck) -> HostResult<Option<&'static str>> {
    let commit = &pending.commit;
    Ok(if pending.rejected.as_ref() == Some(commit) {
        Some(workflow::NOTHING_CHANGED)
    } else if let Some(base) = &pending.feedback_base {
        (commit == base
            || publish::pull_request(task)
                .await?
                .is_some_and(|pr| pr.commit == *commit))
        .then_some("The fix-up must deliver a new commit. The submitted commit was already reviewed or published.")
    } else if pending
        .merge_round
        .as_ref()
        .is_some_and(|round| round.head == *commit || round.base == *commit)
    {
        Some(
            "The conflict round must deliver a new merge commit of the published head and the base.",
        )
    } else if pending.correction_base.as_ref() == Some(commit) {
        Some(
            "The correction must deliver a new commit. The submitted commit is the prior approved candidate.",
        )
    } else {
        None
    })
}

/// Called with the task lock before destroying its Instance.
pub(crate) async fn cancel(host: &dyn Host, task: i64) -> HostResult<()> {
    if let Some(id) = workflow::pending_check(task)
        .await?
        .and_then(|check| check.operation)
    {
        host.cancel_operation(id);
        host.wait_operation(
            id,
            orbit_proto::instance_check::TIMEOUT + Duration::from_secs(60),
        )
        .await?;
    }
    Ok(())
}
