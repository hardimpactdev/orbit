//! Task Instance lifecycle. Task records own the intent, while the core Instance family owns the container.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::Utc;
use orbit_ext_ai_router::TaskPolicy;
use orbit_extension::{
    AgentHomeFile, Host, HostResult, OperationFacts, OperationOutput, OperationStatus, Refusal,
    RestrictedClone,
};
use serde::{Deserialize, Serialize};

use crate::{
    SLUG, check,
    model::{AttentionReason, TaskStatus},
    publish, runner,
    store::{self, Row},
    tasks, workflow,
};

const INSTANCE_TIMEOUT: Duration = Duration::from_hours(2);
const PROVISION: &str = "tasks.provision";
/// Core clone admission's refusal while the Project's default is creating, refreshing, failed or catching up.
const SEED_IN_FLIGHT: &str = "instance.default_seed_in_flight";

/// A requested start's optional task model policy, as its validated request body.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_requests: Option<u64>,
}

impl Start {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let start = if body.is_empty() {
            Self::default()
        } else {
            serde_json::from_slice(body).map_err(|_| {
                crate::validation("Send an optional list of allowed_models and max_requests.")
            })?
        };
        start.policy()?;
        Ok(start)
    }

    fn requested(&self) -> bool {
        self.allowed_models.is_some() || self.max_requests.is_some()
    }

    fn policy(&self) -> HostResult<Option<TaskPolicy>> {
        if !self.requested() {
            return Ok(None);
        }
        let models = self.allowed_models.clone().unwrap_or_else(default_models);
        for required in workflow::required_models() {
            if !models.iter().any(|model| model == required) {
                return Err(crate::validation(format!(
                    "allowed_models must include the task role model {required}."
                )));
            }
        }
        TaskPolicy::new(models, self.max_requests).map(Some)
    }

    /// The policy a waiting start stored with its wait.
    fn stored(text: &str) -> HostResult<Self> {
        serde_json::from_str(text)
            .map_err(|_| Refusal::new(500, "internal", "Could not read the waiting start policy."))
    }

    fn stored_text(&self) -> Option<String> {
        self.requested()
            .then(|| serde_json::to_string(self).ok())
            .flatten()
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

/// Who asked for a provisioning attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// `task:start`.
    Requested,
    /// The Project's default finished refreshing, or the Gateway started, while the start waited.
    Resumed,
}

/// What a provisioning attempt reached.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum Outcome {
    Started { task_id: i64, instance_id: i64 },
    Waiting { task_id: i64, waiting: WaitingView },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct WaitingView {
    code: &'static str,
    message: String,
}

pub(crate) async fn start(
    host: Arc<dyn Host>,
    id: i64,
    start: Start,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    let instance = store::task_instance(id).await?.and_then(|i| i.instance_id);
    check_start(&task, instance)?;
    // A task that already has its Instance no longer needs its runner node to take a new one.
    if instance.is_none()
        && let Some(runner) = runner::effective(&task).await?
    {
        runner::admit(&host, &runner).await?;
    }
    let worker = Arc::clone(&host);
    host.start_operation_with_output(
        PROVISION,
        lock,
        Box::pin(async move {
            OperationOutput::new(attempt(&worker, id, Some(start), Trigger::Requested).await?)
        }),
    )
    .await
}

/// How a resume claims its task's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    /// Waits for a start, cancel or complete that holds the task, then reads the task again.
    Wait,
    /// Skips a task another caller holds: that caller settles it. For Gateway start and switch changes, which must
    /// not wait on a task.
    Try,
}

/// Tasks with a resume worker, and whether a signal came after the worker last read its task.
static RESUMING: LazyLock<Mutex<HashMap<i64, bool>>> = LazyLock::new(Mutex::default);

fn resuming() -> std::sync::MutexGuard<'static, HashMap<i64, bool>> {
    RESUMING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The one resume worker of a task. Dropping it, even mid-await, lets the next signal start a new worker.
struct Worker(i64);

impl Worker {
    /// Claims the task's worker, or tells the running worker to read the task again once more.
    fn claim(task: i64) -> Option<Self> {
        let mut workers = resuming();
        if let Some(again) = workers.get_mut(&task) {
            *again = true;
            return None;
        }
        workers.insert(task, false);
        Some(Self(task))
    }

    /// Marks the task as read: a signal from here on needs another round.
    fn reading(&self) {
        if let Some(again) = resuming().get_mut(&self.0) {
            *again = false;
        }
    }

    /// Whether a signal came after the last read.
    fn again(&self) -> bool {
        resuming().get(&self.0).copied().unwrap_or(false)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        resuming().remove(&self.0);
    }
}

/// Resumes the requested starts of one Project, or of every Project. Each resume starts a new `tasks.provision`
/// Operation; this returns once each task's worker has read the task after the last signal it received.
pub(crate) async fn resume_waiting(
    host: &Arc<dyn Host>,
    project: Option<i64>,
    claim: Claim,
) -> HostResult<()> {
    let resumes = store::requested_starts(project)
        .await?
        .into_iter()
        .map(|id| resume_task(Arc::clone(host), id, claim));
    futures::future::join_all(resumes).await;
    Ok(())
}

async fn resume_task(host: Arc<dyn Host>, id: i64, claim: Claim) {
    let Some(worker) = Worker::claim(id) else {
        return;
    };
    loop {
        if let Err(error) = resume(Arc::clone(&host), &worker, claim).await {
            tracing::warn!(
                task = id,
                code = error.code,
                "a requested task start did not resume"
            );
        }
        // A signal during the attempt: read the task again once the attempt ends and releases the task lock.
        if !worker.again() {
            return;
        }
    }
}

async fn resume(host: Arc<dyn Host>, worker: &Worker, claim: Claim) -> HostResult<()> {
    let id = worker.0;
    let lock = match claim {
        Claim::Wait => host.lock(SLUG, &id.to_string()).await?,
        Claim::Try => {
            let Ok(lock) = host.try_lock(SLUG, &id.to_string()) else {
                // The holder settles the task, and its end is no admission change: no second round.
                worker.reading();
                return Ok(());
            };
            lock
        }
    };
    worker.reading();
    // Read again under the lock: a cancel, or a start that went through or failed for good, ended the request.
    let Some(task) = store::get(id).await? else {
        return Ok(());
    };
    let requested = store::task_instance(id)
        .await?
        .is_some_and(|binding| binding.requested && binding.instance_id.is_none());
    if !requested || tasks::status_of(&task)? != TaskStatus::Todo {
        return Ok(());
    }
    let worker = Arc::clone(&host);
    // The same Operation as a requested start, so a resumed one records its `waiting` or started result too.
    host.start_operation_with_output(
        PROVISION,
        lock,
        Box::pin(async move {
            OperationOutput::new(attempt(&worker, id, None, Trigger::Resumed).await?)
        }),
    )
    .await?;
    Ok(())
}

/// One provisioning attempt. A refusal because the default is not ready records the wait; any other failure ends it
/// and is not retried.
async fn attempt(
    host: &Arc<dyn Host>,
    id: i64,
    start: Option<Start>,
    trigger: Trigger,
) -> HostResult<Outcome> {
    match provision(&**host, id, start).await {
        Ok(Provisioned::Instance(instance)) => {
            if let Err(error) = workflow::start(host, id).await {
                // The copy is ready; the implementer's first turn is what failed.
                turn_failed(id, trigger, &error).await?;
                return Err(error);
            }
            Ok(Outcome::Started {
                task_id: id,
                instance_id: instance,
            })
        }
        Ok(Provisioned::Waiting(waiting)) => Ok(Outcome::Waiting {
            task_id: id,
            waiting,
        }),
        Err(error) => {
            end_wait(id, trigger, &error).await?;
            Err(error)
        }
    }
}

/// A resumed start whose copy is ready but whose first implementer turn could not be handed off: the task needs
/// attention for the turn, not the start. A requested start reports it to its caller, who retries with `task:start`.
async fn turn_failed(id: i64, trigger: Trigger, error: &Refusal) -> HostResult<()> {
    if trigger != Trigger::Resumed {
        return Ok(());
    }
    tasks::transaction(async {
        if store::flag(
            id,
            AttentionReason::TurnFailed,
            Some(&error.message),
            Utc::now(),
        )
        .await?
        {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await
}

/// Ends the request after a failure that waiting cannot fix. A resumed start has no caller, so the task needs
/// attention.
async fn end_wait(id: i64, trigger: Trigger, error: &Refusal) -> HostResult<()> {
    tasks::transaction(async {
        let mut changed = store::end_request(id).await?;
        if trigger == Trigger::Resumed {
            changed |= store::flag(
                id,
                AttentionReason::StartFailed,
                Some(&error.message),
                Utc::now(),
            )
            .await?;
        }
        if changed {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await
}

enum Provisioned {
    Instance(i64),
    Waiting(WaitingView),
}

async fn provision(host: &dyn Host, id: i64, start: Option<Start>) -> HostResult<Provisioned> {
    let requested = start.is_some();
    let (project, binding, runner) = tasks::transaction(async {
        let task = group(id).await?;
        let runner = runner::effective(&task).await?;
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
                requested: false,
                waiting: None,
                start_policy: None,
            }
        };
        if requested && binding.instance_id.is_none() {
            store::request_start(id, Utc::now()).await?;
        }
        Ok((task.project_id, binding, runner))
    })
    .await?;
    // A start without a policy keeps the one its waiting start stored.
    let start = match (start, binding.start_policy.as_deref()) {
        (Some(start), _) if start.requested() => start,
        (_, Some(stored)) => Start::stored(stored)?,
        (start, None) => start.unwrap_or_default(),
    };
    let policy = start.policy()?;
    if let Some(instance) = binding.instance_id {
        if host
            .instance(instance)
            .await?
            .is_some_and(|i| i.status == "active")
        {
            if let Some(policy) = policy {
                policy.apply(host, instance).await?;
            }
            return Ok(Provisioned::Instance(instance));
        }
        return Err(Refusal::conflict(
            "tasks.instance_unavailable",
            "The provisioned task Instance is no longer active.",
        ));
    }
    let name = binding.name;
    let cloned = host
        .instance_clone(RestrictedClone {
            project,
            name: name.clone(),
            files: receipt_files(),
            runner: runner.as_ref().map(runner::Runner::target),
        })
        .await;
    let (instance, operation) = match cloned {
        Ok(cloned) => cloned,
        Err(refusal) if refusal.code == SEED_IN_FLIGHT => {
            let stored = start.stored_text();
            tasks::transaction(async {
                store::wait(
                    id,
                    SEED_IN_FLIGHT,
                    &refusal.message,
                    stored.as_deref(),
                    Utc::now(),
                )
                .await?;
                tasks::publish(tasks::UPDATED, id).await
            })
            .await?;
            return Ok(Provisioned::Waiting(WaitingView {
                code: SEED_IN_FLIGHT,
                message: refusal.message,
            }));
        }
        Err(refusal) => {
            if runner.is_some() {
                release_refused(host, id, project, &name).await?;
            }
            return Err(refusal);
        }
    };
    wait(host, operation).await?;
    let policy = match policy {
        Some(policy) => policy,
        None => TaskPolicy::new(default_models(), None)?,
    };
    policy.apply(host, instance).await?;
    tasks::transaction(async {
        store::provisioned(id, instance, Utc::now()).await?;
        clear_start_failed(id).await?;
        workflow::changed(id).await
    })
    .await?;
    crate::relay::changed(host).await;
    Ok(Provisioned::Instance(instance))
}

/// A macOS runner start that core refused at once (an unknown, offline or non-macOS node, no free Conn port, an invalid
/// template) made no Instance, so its reserved name goes with the request and the task is configurable again. A name
/// whose Instance an earlier attempt made stays for the retry or the cancel.
async fn release_refused(host: &dyn Host, id: i64, project: i64, name: &str) -> HostResult<()> {
    if host.restricted_instance(project, name).await?.is_some() {
        return Ok(());
    }
    tasks::transaction(async {
        if store::release_reservation(id).await? {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await
}

/// A start that went through clears an earlier resumed start's failure.
async fn clear_start_failed(id: i64) -> HostResult<()> {
    let failed = store::get(id)
        .await?
        .and_then(|task| task.attention)
        .is_some_and(|attention| attention.reason == AttentionReason::StartFailed);
    if failed {
        store::clear(id, Utc::now()).await?;
    }
    Ok(())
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
            tasks::transaction(async {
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

#[cfg(test)]
mod tests {
    use super::Start;

    #[test]
    fn a_waiting_start_keeps_only_a_requested_policy() {
        assert_eq!(Start::parse(b"").unwrap().stored_text(), None);
        let text = Start::parse(br#"{"max_requests": 7}"#)
            .unwrap()
            .stored_text()
            .unwrap();
        assert_eq!(text, r#"{"max_requests":7}"#);
        let stored = Start::stored(&text).unwrap();
        assert!(stored.requested());
        assert_eq!(stored.max_requests, Some(7));
    }
}
