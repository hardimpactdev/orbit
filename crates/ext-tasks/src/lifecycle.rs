//! Task Instance lifecycle. Task records own the intent, while the core Instance family owns the container.

use std::{sync::Arc, time::Duration};

use chrono::Utc;
use orbit_ext_ai_router::TaskPolicy;
use orbit_extension::{
    AgentHomeFile, Host, HostResult, OperationFacts, OperationStatus, Refusal, RestrictedClone,
};
use serde::Deserialize;

use crate::{
    SLUG, check,
    model::TaskStatus,
    publish,
    store::{self, Row},
    tasks, workflow,
};

const INSTANCE_TIMEOUT: Duration = Duration::from_hours(2);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    allowed_models: Option<Vec<String>>,
    max_requests: Option<u64>,
}

impl Start {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Option<TaskPolicy>> {
        let start = if body.is_empty() {
            Self::default()
        } else {
            serde_json::from_slice(body).map_err(|_| {
                crate::validation("Send an optional list of allowed_models and max_requests.")
            })?
        };
        if start.allowed_models.is_none() && start.max_requests.is_none() {
            return Ok(None);
        }
        let models = start.allowed_models.unwrap_or_else(default_models);
        for required in workflow::required_models() {
            if !models.iter().any(|model| model == required) {
                return Err(crate::validation(format!(
                    "allowed_models must include the task role model {required}."
                )));
            }
        }
        TaskPolicy::new(models, start.max_requests).map(Some)
    }
}

fn default_models() -> Vec<String> {
    workflow::required_models()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

async fn group(id: i64) -> HostResult<Row> {
    let task = tasks::find(id).await?;
    if task.parent_id.is_some() {
        return Err(Refusal::conflict(
            "tasks.subtask_lifecycle",
            "The task Instance belongs to the top-level task.",
        ));
    }
    Ok(task)
}

fn check_start(task: &Row, instance: Option<i64>) -> HostResult<()> {
    let status = tasks::status_of(task)?;
    if status == TaskStatus::Todo
        || (matches!(status, TaskStatus::Running | TaskStatus::Reviewing) && instance.is_some())
    {
        return Ok(());
    }
    Err(Refusal::conflict(
        "tasks.not_ready",
        "Start a task in todo.",
    ))
}

pub(crate) async fn start(
    host: Arc<dyn Host>,
    id: i64,
    policy: Option<TaskPolicy>,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    check_start(
        &group(id).await?,
        store::task_instance(id).await?.and_then(|i| i.instance_id),
    )?;
    let worker = Arc::clone(&host);
    host.start_operation(
        "tasks.provision",
        lock,
        Box::pin(async move {
            provision(&*worker, id, policy).await?;
            workflow::start(&worker, id).await
        }),
    )
    .await
}

async fn provision(host: &dyn Host, id: i64, policy: Option<TaskPolicy>) -> HostResult<i64> {
    let (project, binding) = tasks::transaction(async || {
        let task = group(id).await?;
        let binding = store::task_instance(id).await?;
        check_start(&task, binding.as_ref().and_then(|i| i.instance_id))?;
        let binding = if let Some(binding) = binding {
            binding
        } else {
            let name = format!("task-{id}-{}", uuid::Uuid::new_v4().simple());
            store::reserve_instance(id, &name).await?;
            store::TaskInstance {
                name,
                instance_id: None,
            }
        };
        Ok((task.project_id, binding))
    })
    .await?;
    if let Some(instance) = binding.instance_id {
        if host
            .instance(instance)
            .await?
            .is_some_and(|i| i.status == "active")
        {
            if let Some(policy) = policy {
                policy.apply(host, instance).await?;
            }
            return Ok(instance);
        }
        return Err(Refusal::conflict(
            "tasks.instance_unavailable",
            "The provisioned task Instance is no longer active.",
        ));
    }
    let (instance, operation) = host
        .instance_clone(RestrictedClone {
            project,
            name: binding.name,
            files: receipt_files(),
        })
        .await?;
    wait(host, operation).await?;
    let policy = match policy {
        Some(policy) => policy,
        None => TaskPolicy::new(default_models(), None)?,
    };
    policy.apply(host, instance).await?;
    tasks::transaction(async || {
        store::provisioned(id, instance, Utc::now()).await?;
        workflow::changed(id).await
    })
    .await?;
    crate::relay::changed(host).await;
    Ok(instance)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum End {
    Cancel,
    Complete,
}

impl End {
    fn status(self) -> TaskStatus {
        match self {
            Self::Cancel => TaskStatus::Cancelled,
            Self::Complete => TaskStatus::Completed,
        }
    }

    fn check(self, task: &Row) -> HostResult<()> {
        match (self, tasks::status_of(task)?) {
            (Self::Cancel, TaskStatus::Completed) => Err(Refusal::conflict(
                "tasks.not_cancellable",
                "A completed task cannot be cancelled.",
            )),
            (Self::Complete, status)
                if !matches!(status, TaskStatus::WaitingForReview | TaskStatus::Completed) =>
            {
                Err(Refusal::conflict(
                    "tasks.not_completable",
                    "Complete a task that is waiting for review.",
                ))
            }
            _ => Ok(()),
        }
    }
}

pub(crate) async fn end(
    host: Arc<dyn Host>,
    id: i64,
    end: End,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    end.check(&group(id).await?)?;
    let worker = Arc::clone(&host);
    host.start_operation(
        "tasks.cancel",
        lock,
        Box::pin(async move {
            let task = group(id).await?;
            end.check(&task)?;
            match end {
                End::Cancel => check::cancel(&*worker, id).await?,
                End::Complete => publish::release(&worker, id).await?,
            }
            if let Some(binding) = store::task_instance(id).await? {
                // Recover a clone created just before a Gateway restart, even if its ID was never recorded here.
                let instance = match binding.instance_id {
                    Some(instance) => Some(instance),
                    None => {
                        worker
                            .restricted_instance(task.project_id, &binding.name)
                            .await?
                    }
                };
                if let Some(instance) = instance {
                    if matches!(end, End::Complete)
                        && tasks::status_of(&task)? != TaskStatus::Completed
                        && let Ok(id) = u64::try_from(instance)
                    {
                        workflow::complete(&*worker, task.id, id).await?;
                    }
                    if let Some(operation) = worker.instance_destroy(instance).await? {
                        // Core destroy runs extension teardown (including the AI Router key) before deleting the Instance row.
                        wait(&*worker, operation).await?;
                    }
                }
            }
            tasks::transaction(async || {
                store::end(id, end.status(), Utc::now()).await?;
                workflow::stop(id).await?;
                workflow::changed(id).await
            })
            .await?;
            crate::relay::changed(&*worker).await;
            if let Ok(listener) =
                laravel::resolve::<dyn orbit_extension::task_groups::TaskGroupFinished>().await
                && let Err(error) = listener
                    .task_group_finished(&*worker, task.project_id)
                    .await
            {
                tracing::warn!(
                    project = task.project_id,
                    code = error.code,
                    "Task group end notification failed"
                );
            }
            Ok(())
        }),
    )
    .await
}

async fn wait(host: &dyn Host, operation: OperationFacts) -> HostResult<()> {
    let operation = if operation.status == OperationStatus::Running {
        host.wait_operation(operation.id, INSTANCE_TIMEOUT).await?
    } else {
        operation
    };
    if operation.status == OperationStatus::Succeeded {
        return Ok(());
    }
    Err(Refusal::conflict(
        "tasks.instance_operation_failed",
        operation
            .error
            .unwrap_or_else(|| format!("{} failed.", operation.kind)),
    ))
}

fn receipt_files() -> Vec<AgentHomeFile> {
    [
        (
            ".orbit/receipt/SKILL.md",
            include_str!("receipt/SKILL.md"),
            false,
        ),
        (
            ".orbit/orbit-receipt",
            include_str!("receipt/orbit-receipt"),
            true,
        ),
    ]
    .into_iter()
    .map(|(path, content, executable)| AgentHomeFile {
        path: path.into(),
        content: content.into(),
        executable,
    })
    .collect()
}
