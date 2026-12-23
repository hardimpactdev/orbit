//! Project check configuration and the Gateway-owned check Operation.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use orbit_extension::{
    Host, HostResult, OperationFacts, OperationOutput, OperationStatus, Refusal,
};
use orbit_proto::{
    instance_check::{Checked, Commit, ObjectiveCommand},
    rpc,
};
use serde_json::{Value, json};
use uuid::Uuid;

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

/// The `tasks.check` Operation's code when a Gateway restart cut it off while it ran.
pub(crate) const INTERRUPTED: &str = "operation.interrupted";

/// Whether `op` is a check a Gateway restart cut off: its node may still be running its order, or have run it.
pub(crate) fn interrupted(op: &OperationFacts) -> bool {
    op.kind == "tasks.check"
        && op.status == OperationStatus::Failed
        && op.error_code.as_deref() == Some(INTERRUPTED)
}

/// The Operation whose first `instance.check` order the interrupted check `op` sent: its own, or the one it sent again
/// itself, so any number of restarts keep the first check's order.
fn order_operation(op: &OperationFacts) -> Uuid {
    op.input
        .get("order_operation")
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
        .unwrap_or(op.id)
}

/// Called with the task lock. The Operation holds a separate claim while the node runs the check. A pending check whose
/// Operation a Gateway restart cut off sends that check's order again, never a second one.
pub(crate) fn start(
    host: &Arc<dyn Host>,
    task: i64,
    pending: PendingCheck,
) -> futures::future::BoxFuture<'_, HostResult<()>> {
    Box::pin(async move {
        let previous = match pending.operation {
            Some(id) => host.operation(id).await?,
            None => None,
        };
        if previous
            .as_ref()
            .is_some_and(|op| op.status == OperationStatus::Running)
        {
            return Ok(());
        }
        let order_operation = previous
            .as_ref()
            .filter(|op| interrupted(op))
            .map(order_operation);
        let group = tasks::find(task).await?;
        let command = command(group.project_id).await?;
        let objectives: Vec<_> = crate::objective::commands(group.objectives.as_deref())
            .map(|(item, command)| ObjectiveCommand {
                id: item.id.clone(),
                command: command.to_owned(),
                directory: item.directory.clone(),
            })
            .collect();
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
            kind: task_checks::Kind::of(command.as_deref(), &objectives),
            refusal: unchanged,
        };
        let PendingCheck {
            handoff_id,
            commit,
            merge_round,
            ..
        } = pending;
        let mut input = crate::operation_input(task);
        if let Some(id) = order_operation {
            input["order_operation"] = json!(id.to_string());
        }
        // The work is immutable during checking. Keep only the IDs in Operation input so
        // a resend of a pre-deliverable order still expects the original empty answer.
        let mut deliverables = Vec::new();
        if unchanged.is_none() {
            let work = tasks::find(pending.work).await?;
            for item in work.deliverables.into_iter().flatten() {
                if let crate::deliverable::Deliverable::Command {
                    id,
                    command,
                    directory,
                    ..
                } = item
                {
                    deliverables.push(orbit_proto::instance_check::Command {
                        id,
                        command,
                        directory,
                        covered: false,
                    });
                }
            }
            if let Some(op) = previous.as_ref().filter(|op| interrupted(op)) {
                let ids = op.input["deliverables"].as_array();
                deliverables.retain(|d| ids.is_some_and(|ids| ids.iter().any(|id| id == &d.id)));
            }
            if !deliverables.is_empty() {
                input["deliverables"] =
                    json!(deliverables.iter().map(|d| &d.id).collect::<Vec<_>>());
            }
        }
        let op = host
            .start_internal_operation_with_input(
                "tasks.check",
                input,
                lock,
                Box::pin(async move {
                    let started = Instant::now();
                    let result = if let Some(output) = unchanged {
                        Ok(Checked {
                            objective_results: vec![],
                            project_exit_code: None,
                            deliverables: Vec::new(),
                            exit_code: 1,
                            output: output.into(),
                            report: None,
                        })
                    } else {
                        worker
                            .instance_check(
                                instance,
                                commit.clone(),
                                orbit_extension::CheckCommands {
                                    project: command,
                                    objectives,
                                    deliverables,
                                },
                                merge_round,
                                order_operation,
                            )
                            .await
                    };
                    if matches!(&result, Err(error) if error.code == rpc::CANCELLED) {
                        return result.map(|_| OperationOutput::default());
                    }
                    let (failure, summary) =
                        workflow::check_finished(&worker, task, handoff_id, commit, run, result)
                            .await?;
                    let output = timed_output(summary, started.elapsed())?;
                    match failure {
                        Some(error) if error.code == "tasks.check_failed" => {
                            Err(error.with_details(output.into_json()))
                        }
                        Some(error) => Err(error),
                        None => Ok(output),
                    }
                }),
            )
            .await?;
        workflow::record_check(task, op.id).await
    })
}

fn timed_output(mut summary: Value, elapsed: Duration) -> HostResult<OperationOutput> {
    summary["seconds"] = json!((elapsed.as_secs_f64() * 10.0).round() / 10.0);
    OperationOutput::new(summary)
}

/// Keep the settlement verdict, objective evidence and timing without raw Project output.
pub(crate) fn summary(
    task: i64,
    commit: &Commit,
    settlement: &task_checks::Settlement,
    result: &HostResult<Checked>,
) -> Value {
    let mut value = json!({
        "task_id": task, "commit": commit, "status": settlement.status,
        "exit_code": settlement.exit_code,
    });
    if !settlement.objective_results.is_empty() {
        value["objective_results"] = json!(settlement.objective_results);
    }
    if let Ok(checked) = result
        && settlement.exit_code.is_some()
        && let Some(report) = &checked.report
        && report.is_consistent()
        && report.exit_code == checked.project_exit_code.unwrap_or(checked.exit_code)
    {
        if settlement.objective_results.is_empty() && checked.failed_command().is_none() {
            value["status"] = json!(report.status);
        }
        value["steps"] = report.clone().bounded().steps.into_iter().map(|step| {
            let mut item = json!({"group": label(&step.group), "label": label(&step.step), "result": step.result});
            if let Some(seconds) = step.seconds {
                item["seconds"] = json!(seconds);
            }
            item
        }).collect();
    }
    value
}

/// The wire sanitizer replaces credential separators such as '=' and '@' with underscores.
fn label(text: &str) -> &str {
    if [
        text.to_owned(),
        text.replace('_', "="),
        text.replace('_', "@"),
    ]
    .iter()
    .any(|candidate| orbit_redact::redact_credentials(candidate) != *candidate)
    {
        "[redacted]"
    } else {
        text
    }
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
        host.wait_operation(id, orbit_proto::instance_check::CHECK_BUDGET)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_keeps_only_safe_metadata_with_or_without_a_report() {
        let commit = Commit::parse(&"a".repeat(40)).unwrap();
        let run = task_checks::Run {
            kind: task_checks::Kind::Command,
            refusal: None,
        };
        let mut checked: Checked = serde_json::from_value(json!({
            "exit_code": 0, "output": "stdout stderr PASSWORD=hunter2",
            "report": {"status":"passed", "exit_code":0, "steps":[
                {"group":"rust", "step":"test", "result":"passed", "seconds":2.5,
                 "command":"secret", "message":"secret"},
                {"group":"rust", "step":"TOKEN=hunter2", "result":"skipped"}
            ]}
        }))
        .unwrap();
        let report = checked.report.take();
        let expected =
            json!({"task_id":7,"commit":commit,"status":"passed","exit_code":0,"seconds":12.3});
        let receipt = |result: &HostResult<Checked>| {
            timed_output(
                summary(
                    7,
                    &commit,
                    &task_checks::Settlement::of(run, result),
                    result,
                ),
                Duration::from_millis(12340),
            )
            .unwrap()
            .into_json()
        };
        let mut result = Ok(checked);
        assert_eq!(receipt(&result), expected);
        result.as_mut().unwrap().report = report;
        let mut expected = expected;
        expected["steps"] = json!([
            {"group":"rust","label":"test","result":"passed","seconds":2.5},
            {"group":"rust","label":"[redacted]","result":"skipped"}
        ]);
        assert_eq!(receipt(&result), expected);
    }
}
