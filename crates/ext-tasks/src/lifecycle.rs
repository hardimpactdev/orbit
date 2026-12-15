//! Task Instance lifecycle. Task records own the intent, while the core Instance family owns the container.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::Utc;
use orbit_ext_ai_router::TaskPolicy;
use orbit_extension::{
    AgentHomeFile, Host, HostLock, HostResult, LinuxPlacement, OperationFacts, OperationOutput,
    OperationStatus, Refusal, RestrictedClone,
};
use orbit_proto::instance::{INSTANCE_ROLLBACK_DESTROY_FAILED, INSTANCE_VM_LIMIT_REACHED};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    SLUG, check,
    model::{AttentionReason, TaskStatus},
    publish, queue, runner,
    store::{self, Admission, Row},
    tasks, workflow,
};

const INSTANCE_TIMEOUT: Duration = Duration::from_hours(2);
const PROVISION: &str = "tasks.provision";
const TURN: &str = "tasks.turn";
const FINISH: &str = "tasks.finish";
/// Core clone admission's refusal while the Project's default is creating, refreshing, failed or catching up, or the
/// recorded destination's replica refreshes.
const SEED_IN_FLIGHT: &str = "instance.default_seed_in_flight";
/// Core clone admission's refusal when the Project's default is no longer the copy's recorded source.
const DEFAULT_CHANGED: &str = "instance.default_changed";
/// The longest node name: a node's name is its agent's NATS subject token.
const NODE_MAX: usize = 63;

/// A requested start's optional task model policy and Linux destination, as its validated request body.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    #[serde(skip_serializing_if = "Option::is_none")]
    allowed_models: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_requests: Option<u64>,
    /// The typed Linux node of an interactive web task's copy. It is recorded on the reservation, never stored with
    /// a waiting start's policy.
    #[serde(skip)]
    destination: Option<String>,
}

impl Start {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let mut start = if body.is_empty() {
            Self::default()
        } else {
            let mut fields: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(body).map_err(|_| shape())?;
            let destination = fields.remove("destination");
            let mut start: Self =
                serde_json::from_value(serde_json::Value::Object(fields)).map_err(|_| shape())?;
            start.destination = destination
                .map(|d| destination_node(&d))
                .transpose()?
                .flatten();
            start
        };
        start.policy()?;
        if start.destination.as_deref() == Some("") {
            start.destination = None;
        }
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

fn shape() -> Refusal {
    crate::validation(
        "Send an optional list of allowed_models, max_requests, and destination {\"node\": \"<Linux node>\"}.",
    )
}

fn destination_refusal(message: impl Into<String>) -> Refusal {
    Refusal::new(422, "validation.failed", message).with_details(json!({"field": "destination"}))
}

/// Reads `destination`: null, or exactly `{ "node": "<node>" }` naming a node (1 to 63 ASCII letters, digits, `-` or
/// `_`), never a path, address or Cluster.
fn destination_node(value: &serde_json::Value) -> HostResult<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let node = value
        .as_object()
        .filter(|map| map.len() == 1)
        .and_then(|map| map.get("node"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            destination_refusal("destination: must be {\"node\": \"<Linux node>\"} or null")
        })?;
    if !(1..=NODE_MAX).contains(&node.len())
        || !node
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(destination_refusal(format!(
            "destination.node: must name a node of 1 to {NODE_MAX} ASCII letters, digits, `-` or `_`"
        )));
    }
    Ok(Some(node.to_owned()))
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

pub(crate) fn check_start(task: &Row, instance: Option<i64>) -> HostResult<()> {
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
    Started {
        task_id: i64,
        instance_id: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview_url: Option<String>,
    },
    Waiting {
        task_id: i64,
        waiting: WaitingView,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct WaitingView {
    code: &'static str,
    message: String,
}

/// Where a task's Instance runs: on its macOS runner, or on a Linux copy of the Project's default. An interactive
/// task with a macOS runner always starts on it; without one it starts on Linux only for a web-serving Project, with a
/// private preview. Any other interactive task is refused and never falls back to a Linux Instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Mac(runner::Runner),
    Linux {
        /// An interactive web task: a recorded placement and a private preview.
        interactive: bool,
    },
}

impl Target {
    fn runner(&self) -> Option<&runner::Runner> {
        match self {
            Self::Mac(runner) => Some(runner),
            Self::Linux { .. } => None,
        }
    }

    fn interactive_web(&self) -> bool {
        matches!(self, Self::Linux { interactive: true })
    }
}

fn macos_runner_required() -> Refusal {
    Refusal::new(
        422,
        "tasks.macos_runner_required",
        "An interactive task needs a macOS runner (set runner on the task or task_runner on the Project), or a web-serving Project for a Linux copy with a private preview.",
    )
}

/// Whether the task's Project serves web pages, so an interactive task without a macOS runner can run on Linux.
pub(crate) async fn serves_web(host: &dyn Host, project: i64) -> HostResult<bool> {
    Ok(host
        .project_by_id(project)
        .await?
        .is_some_and(|project| project.serves_web))
}

/// The task's target. A recorded Linux placement keeps the task on Linux, so a retry never switches.
pub(crate) async fn target(
    host: &dyn Host,
    task: &Row,
    binding: Option<&store::TaskInstance>,
) -> HostResult<Target> {
    let interactive = task.mode.is_interactive();
    if binding.is_some_and(|binding| binding.placement.is_some()) {
        return Ok(Target::Linux { interactive });
    }
    if let Some(runner) = runner::effective(task).await? {
        return Ok(Target::Mac(runner));
    }
    if interactive && !serves_web(host, task.project_id).await? {
        return Err(macos_runner_required());
    }
    Ok(Target::Linux { interactive })
}

/// A `destination` belongs only to an interactive web task, and never switches the node an earlier start recorded.
fn check_destination(
    target: &Target,
    binding: Option<&store::TaskInstance>,
    destination: Option<&str>,
) -> HostResult<()> {
    let Some(node) = destination else {
        return Ok(());
    };
    if !target.interactive_web() {
        return Err(destination_refusal(
            "destination: only an interactive task without a macOS runner takes a Linux destination",
        ));
    }
    if let Some(recorded) = binding.and_then(|binding| binding.placement.as_ref())
        && recorded.node != node
    {
        return Err(Refusal::conflict(
            "tasks.destination_conflict",
            format!(
                "An earlier start placed this task's copy on node {}; a retry never switches nodes.",
                recorded.node
            ),
        )
        .with_details(json!({"node": recorded.node})));
    }
    Ok(())
}

fn destination_stale(recorded: i64, now: Option<i64>) -> Refusal {
    Refusal::conflict(
        "tasks.destination_stale",
        "The Project's default is no longer the Instance this task's copy was placed against. Cancel the task and start a new one.",
    )
    .with_details(json!({"source_instance_id": recorded, "instance_id": now}))
}

pub(crate) async fn start(
    host: Arc<dyn Host>,
    id: i64,
    start: Start,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    let binding = store::task_instance(id).await?;
    let instance = binding.as_ref().and_then(|i| i.instance_id);
    check_start(&task, instance)?;
    let target = target(&*host, &task, binding.as_ref()).await?;
    check_destination(&target, binding.as_ref(), start.destination.as_deref())?;
    // A task that already has its Instance no longer needs its runner node to take a new one.
    if instance.is_none()
        && let Some(runner) = target.runner()
    {
        runner::admit(&*host, runner, task.project_id).await?;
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

pub(crate) async fn turn(
    host: Arc<dyn Host>,
    id: i64,
    input: workflow::InteractiveTurnInput,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    workflow::check_interactive_turn(&task, &input).await?;
    let worker = Arc::clone(&host);
    host.start_operation_with_output(
        TURN,
        lock,
        Box::pin(async move {
            OperationOutput::new(workflow::interactive_turn(&worker, id, input).await?)
        }),
    )
    .await
}

pub(crate) async fn finish_interactive(
    host: Arc<dyn Host>,
    id: i64,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    workflow::check_interactive_finish(&task).await?;
    let worker = Arc::clone(&host);
    host.start_operation_with_output(
        FINISH,
        lock,
        Box::pin(
            async move { OperationOutput::new(workflow::interactive_finish(&worker, id).await?) },
        ),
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
    start_resumed(&host, lock, id).await
}

/// Starts the provisioning attempt of a resumed or queued start, holding the task's lock until it ends. It is the same
/// Operation as a requested start, so a resumed one records its `waiting` or started result too.
async fn start_resumed(host: &Arc<dyn Host>, lock: HostLock, id: i64) -> HostResult<()> {
    let worker = Arc::clone(host);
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

/// Starts a queued macOS start the host's queue just gave a slot ([`queue`]). It waits for any start or cancel that holds
/// the task, then reads the task again: a start cancelled meanwhile has no reservation any more and is skipped.
pub(crate) async fn start_queued(host: &Arc<dyn Host>, id: i64) -> HostResult<()> {
    let lock = host.lock(SLUG, &id.to_string()).await?;
    let binding = store::task_instance(id).await?;
    let todo = match store::get(id).await? {
        Some(task) => tasks::status_of(&task)? == TaskStatus::Todo,
        None => false,
    };
    let startable = todo
        && binding.as_ref().is_some_and(|binding| {
            binding.requested && binding.instance_id.is_none() && binding.slot_held
        });
    if !startable {
        // A task that already has its Instance (a manual start cloned it meanwhile) keeps the slot its VM holds.
        if binding.is_some_and(|binding| binding.instance_id.is_none()) {
            tasks::transaction(async { Ok(store::drop_slot(id).await?) }).await?;
        }
        return Ok(());
    }
    start_resumed(host, lock, id).await
}

/// One provisioning attempt. A refusal because the default is not ready records the wait; any other failure ends it
/// and is not retried.
async fn attempt(
    host: &Arc<dyn Host>,
    id: i64,
    start: Option<Start>,
    trigger: Trigger,
) -> HostResult<Outcome> {
    match provision(host, id, start).await {
        Ok(Provisioned::Instance(instance)) => {
            if let Err(error) = workflow::start(host, id).await {
                // The copy is ready; the implementer's first turn is what failed.
                turn_failed(id, trigger, &error).await?;
                return Err(error);
            }
            let preview_url = match (store::get(id).await?, store::task_instance(id).await?) {
                (Some(task), Some(binding)) => preview(&**host, &task, &binding)
                    .await?
                    .map(|preview| preview.url),
                _ => None,
            };
            Ok(Outcome::Started {
                task_id: id,
                instance_id: instance,
                preview_url,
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

async fn provision(host: &Arc<dyn Host>, id: i64, start: Option<Start>) -> HostResult<Provisioned> {
    let requested = start.is_some();
    let destination = start.as_ref().and_then(|start| start.destination.clone());
    let (project, binding, target) = tasks::transaction(async {
        let task = group(id).await?;
        let binding = store::task_instance(id).await?;
        check_start(&task, binding.as_ref().and_then(|i| i.instance_id))?;
        // A task that already has its Instance keeps it, whatever its runner configuration says now.
        let target = if binding.as_ref().and_then(|i| i.instance_id).is_none() {
            target(&**host, &task, binding.as_ref()).await?
        } else {
            match runner::effective(&task).await? {
                Some(runner) if binding.as_ref().is_none_or(|b| b.placement.is_none()) => {
                    Target::Mac(runner)
                }
                _ => Target::Linux {
                    interactive: task.mode.is_interactive(),
                },
            }
        };
        check_destination(&target, binding.as_ref(), destination.as_deref())?;
        let mut binding = if let Some(binding) = binding {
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
                host: None,
                slot_held: false,
                placement: None,
            }
        };
        if binding.instance_id.is_none() && target.interactive_web() {
            binding.placement =
                Some(place(&**host, id, task.project_id, &binding, destination).await?);
        }
        if requested && binding.instance_id.is_none() {
            store::request_start(id, Utc::now()).await?;
        }
        Ok((task.project_id, binding, target))
    })
    .await?;
    let runner = target.runner().cloned();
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
                policy.apply(&**host, instance).await?;
            }
            return Ok(Provisioned::Instance(instance));
        }
        return Err(Refusal::conflict(
            "tasks.instance_unavailable",
            "The provisioned task Instance is no longer active.",
        ));
    }
    let name = binding.name;
    // A macOS runner holds one of its host's VM slots from here until its VM is gone, or waits in the host's queue.
    if let Some(runner) = &runner
        && let Some(waiting) = admit_slot(&**host, id, &runner.node, &start).await?
    {
        return Ok(Provisioned::Waiting(waiting));
    }
    let cloned = host
        .instance_clone(RestrictedClone {
            project,
            name: name.clone(),
            files: receipt_files(),
            runner: runner.as_ref().map(runner::Runner::target),
            placement: binding.placement.as_ref().map(|placement| LinuxPlacement {
                node: placement.node.clone(),
                source: placement.source,
            }),
            preview: target.interactive_web(),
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
        Err(refusal) if refusal.code == DEFAULT_CHANGED => {
            let recorded = binding
                .placement
                .as_ref()
                .map_or(0, |placement| placement.source);
            let now = refusal
                .details
                .as_ref()
                .and_then(|details| details["instance_id"].as_i64());
            return Err(destination_stale(recorded, now));
        }
        Err(refusal) => {
            if let Some(runner) = &runner {
                release_refused(host, id, project, &name, &runner.node).await?;
            }
            return Err(refusal);
        }
    };
    let finished = finish(&**host, operation).await?;
    if finished.status != OperationStatus::Succeeded {
        if let Some(runner) = &runner
            && let Some(waiting) = clone_failed(host, id, &runner.node, &finished, &start).await?
        {
            return Ok(Provisioned::Waiting(waiting));
        }
        if finished.error_code.as_deref() == Some(INSTANCE_ROLLBACK_DESTROY_FAILED) {
            return Err(Refusal::conflict(
                INSTANCE_ROLLBACK_DESTROY_FAILED,
                finished
                    .error
                    .unwrap_or_else(|| format!("{} failed.", finished.kind)),
            ));
        }
        return Err(failed(finished));
    }
    let policy = match policy {
        Some(policy) => policy,
        None => TaskPolicy::new(default_models(), None)?,
    };
    policy.apply(&**host, instance).await?;
    tasks::transaction(async {
        store::provisioned(id, instance, Utc::now()).await?;
        clear_start_failed(id).await?;
        workflow::changed(id).await
    })
    .await?;
    crate::relay::changed(&**host).await;
    Ok(Provisioned::Instance(instance))
}

/// The placement of an interactive web task's copy: the one an earlier start recorded, or, at the first start, the
/// requested destination (the default's own node when none) and the Project's current default, recorded in the same
/// transaction as the reservation. A default that is no longer the recorded source ends the start
/// (`tasks.destination_stale`): the copy never moves to the new default or to another node.
async fn place(
    host: &dyn Host,
    id: i64,
    project: i64,
    binding: &store::TaskInstance,
    destination: Option<String>,
) -> HostResult<store::Placement> {
    let default = host.project_default(project).await?;
    if let Some(recorded) = &binding.placement {
        if default.as_ref().map(|d| d.id) != Some(recorded.source) {
            return Err(destination_stale(
                recorded.source,
                default.as_ref().map(|d| d.id),
            ));
        }
        return Ok(recorded.clone());
    }
    let default = default.ok_or_else(|| {
        Refusal::conflict(
            "instance.default_missing",
            "The Project has no default Instance.",
        )
    })?;
    let placement = store::Placement {
        node: destination.unwrap_or(default.node),
        source: default.id,
    };
    store::record_placement(id, &placement).await?;
    Ok(placement)
}

/// The private preview of an interactive Linux task's copy: only once the copy is active and its own private Route
/// under the configured suffix is live, bound to this task's Instance and node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Preview {
    pub url: String,
    pub node: String,
}

pub(crate) async fn preview(
    host: &dyn Host,
    task: &Row,
    binding: &store::TaskInstance,
) -> HostResult<Option<Preview>> {
    let (Some(placement), Some(id)) = (&binding.placement, binding.instance_id) else {
        return Ok(None);
    };
    if !task.mode.is_interactive() || tasks::status_of(task)?.ended() {
        return Ok(None);
    }
    let Some(facts) = host.instance(id).await? else {
        return Ok(None);
    };
    let domain = format!("{}.{}", binding.name, host.domain_suffix());
    if facts.project_id != task.project_id
        || facts.name != binding.name
        || facts.node != placement.node
        || !facts.restricted
        || facts.production
        || facts.status != "active"
        || facts.domain.as_deref() != Some(domain.as_str())
    {
        return Ok(None);
    }
    let live = host.route(&domain).await?.is_some_and(|route| {
        route.instance_id == Some(id)
            && route.node == facts.node
            && route.publication == "private"
            && route.status == "active"
    });
    Ok(live.then(|| Preview {
        url: format!("https://{domain}"),
        node: facts.node,
    }))
}

/// Takes a slot of the macOS host for the start, or queues it in FIFO order and answers its wait.
async fn admit_slot(
    host: &dyn Host,
    id: i64,
    node: &str,
    start: &Start,
) -> HostResult<Option<WaitingView>> {
    let stored = start.stored_text();
    tasks::transaction(async {
        let cap = host
            .node(node)
            .await?
            .map_or(0, |facts| facts.max_concurrent_vms);
        let now = Utc::now();
        match store::admit(id, node, cap, now).await? {
            Admission::Slot => Ok(None),
            Admission::Queued { position } => {
                let message = vm_limit_message(node, cap, position);
                store::wait(
                    id,
                    INSTANCE_VM_LIMIT_REACHED,
                    &message,
                    stored.as_deref(),
                    now,
                )
                .await?;
                tasks::publish(tasks::UPDATED, id).await?;
                Ok(Some(WaitingView {
                    code: INSTANCE_VM_LIMIT_REACHED,
                    message,
                }))
            }
        }
    })
    .await
}

fn vm_limit_message(node: &str, cap: u8, position: i64) -> String {
    format!(
        "Node {node} runs at most {cap} task VMs at once; this start waits in its queue (place {position}) for a free slot."
    )
}

/// A macOS clone's `instance.create` that failed. A host at its own VM limit created nothing, so the start returns its
/// slot and queues again at its original place, and no timer retries it: the next release or cap increase wakes it.
/// A create whose rollback could not destroy its VM keeps the slot held and wakes no one: the VM may still run, and only
/// a later destroy that succeeds (the task's cancel) frees the slot. Any other failure gives the slot back and wakes the
/// host's queue; the caller ends the request.
async fn clone_failed(
    host: &Arc<dyn Host>,
    id: i64,
    node: &str,
    finished: &OperationFacts,
    start: &Start,
) -> HostResult<Option<WaitingView>> {
    if finished.error_code.as_deref() == Some(INSTANCE_VM_LIMIT_REACHED) {
        let stored = start.stored_text();
        let message = format!(
            "Node {node} refused the VM: the host is at its own VM limit. The start waits in its queue for a free slot."
        );
        tasks::transaction(async {
            store::requeue(
                id,
                INSTANCE_VM_LIMIT_REACHED,
                &message,
                stored.as_deref(),
                Utc::now(),
            )
            .await?;
            tasks::publish(tasks::UPDATED, id).await
        })
        .await?;
        return Ok(Some(WaitingView {
            code: INSTANCE_VM_LIMIT_REACHED,
            message,
        }));
    }
    if finished.error_code.as_deref() == Some(INSTANCE_ROLLBACK_DESTROY_FAILED) {
        return Ok(None);
    }
    tasks::transaction(async { Ok(store::drop_slot(id).await?) }).await?;
    queue::wake(host, node).await;
    Ok(None)
}

/// A macOS runner start that core refused at once (an unknown, offline or non-macOS node, no free Conn port, an invalid
/// template) made no Instance, so its reserved name goes with the request and the task is configurable again. A name
/// whose Instance an earlier attempt made stays for the retry or the cancel.
async fn release_refused(
    host: &Arc<dyn Host>,
    id: i64,
    project: i64,
    name: &str,
    node: &str,
) -> HostResult<()> {
    if host.restricted_instance(project, name).await?.is_some() {
        return Ok(());
    }
    tasks::transaction(async {
        if store::release_reservation(id).await? {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await?;
    // The reservation held the slot: the host's queue can use it now.
    queue::wake(host, node).await;
    Ok(())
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

    pub(crate) fn check(self, task: &Row) -> HostResult<()> {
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
            let binding = store::task_instance(id).await?;
            // A task ending while it holds a slot frees it once its VM is gone; one that only queued holds none.
            let slot_host = binding
                .as_ref()
                .filter(|binding| binding.slot_held)
                .and_then(|binding| binding.host.clone());
            if let Some(binding) = binding {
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
            if let Some(node) = slot_host {
                // The release committed with the end of the task; now the host's queue may start the next start.
                queue::wake(&worker, &node).await;
            }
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

/// Waits for the Operation to end.
async fn finish(host: &dyn Host, operation: OperationFacts) -> HostResult<OperationFacts> {
    if operation.status == OperationStatus::Running {
        host.wait_operation(operation.id, INSTANCE_TIMEOUT).await
    } else {
        Ok(operation)
    }
}

fn failed(operation: OperationFacts) -> Refusal {
    Refusal::conflict(
        "tasks.instance_operation_failed",
        operation
            .error
            .unwrap_or_else(|| format!("{} failed.", operation.kind)),
    )
}

async fn wait(host: &dyn Host, operation: OperationFacts) -> HostResult<()> {
    let operation = finish(host, operation).await?;
    if operation.status == OperationStatus::Succeeded {
        return Ok(());
    }
    Err(failed(operation))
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
    use super::{Start, Target, check_destination};
    use crate::store::{Placement, TaskInstance};

    #[test]
    fn a_destination_is_one_typed_node_never_stored_with_the_policy() {
        let start =
            Start::parse(br#"{"max_requests": 3, "destination": {"node": "dev-2"}}"#).unwrap();
        assert_eq!(start.destination.as_deref(), Some("dev-2"));
        assert_eq!(
            start.stored_text().as_deref(),
            Some(r#"{"max_requests":3}"#)
        );
        assert_eq!(
            Start::parse(br#"{"destination": null}"#)
                .unwrap()
                .destination,
            None
        );
        for body in [
            &br#"{"destination": "dev"}"#[..],
            br#"{"destination": {"node": "../dev"}}"#,
            br#"{"destination": {"node": "10.0.0.1"}}"#,
            br#"{"destination": {"node": "dev", "cluster": 1}}"#,
            br#"{"destination": {}}"#,
        ] {
            let refused = Start::parse(body).unwrap_err();
            assert_eq!(
                refused.code,
                "validation.failed",
                "{}",
                String::from_utf8_lossy(body)
            );
            assert_eq!(refused.details.unwrap()["field"], "destination");
        }
        assert_eq!(
            Start::parse(br#"{"node": "dev"}"#).unwrap_err().code,
            "validation_failed"
        );
    }

    #[test]
    fn a_destination_belongs_to_an_interactive_web_task_and_never_switches() {
        let binding = TaskInstance {
            name: "task-1-a".into(),
            instance_id: None,
            requested: false,
            waiting: None,
            start_policy: None,
            host: None,
            slot_held: false,
            placement: Some(Placement {
                node: "dev".into(),
                source: 7,
            }),
        };
        let web = Target::Linux { interactive: true };
        assert!(check_destination(&web, Some(&binding), Some("dev")).is_ok());
        assert!(check_destination(&web, Some(&binding), None).is_ok());
        let conflict = check_destination(&web, Some(&binding), Some("other")).unwrap_err();
        assert_eq!(
            (conflict.status, conflict.code),
            (409, "tasks.destination_conflict")
        );
        assert_eq!(conflict.details.unwrap()["node"], "dev");
        for target in [
            Target::Linux { interactive: false },
            Target::Mac(crate::runner::Runner {
                node: "nick".into(),
                vm_template: "nick-vm".into(),
            }),
        ] {
            let refused = check_destination(&target, None, Some("dev")).unwrap_err();
            assert_eq!((refused.status, refused.code), (422, "validation.failed"));
        }
    }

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
