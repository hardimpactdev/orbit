//! Task Instance lifecycle. Task records own the intent, while the core Instance family owns the container.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use chrono::Utc;
use orbit_ext_ai_router::InstanceCredentials;
use orbit_extension::{
    AgentHomeFile, Elsewhere, Host, HostLock, HostResult, INSTANCE_TASK_CAPACITY_REACHED,
    InstanceFacts, MacRunner, OperationFacts, OperationOutput, OperationStatus, ProjectFacts,
    Refusal, RestrictedClone, RouteFacts, TaskPageFacts,
    counters::TaskResult,
    task_groups::{PreparedInstance, TaskEnd},
    task_merge::PullRequestState,
};
use orbit_proto::{
    conn::TurnFailureReason,
    instance::{
        INSTANCE_ROLLBACK_DESTROY_FAILED, INSTANCE_VM_LIMIT_REACHED,
        INSTANCE_VM_TEMPLATE_UNVERIFIED,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    SLUG, check, counts, dependencies, failover,
    model::{AttentionReason, TaskStatus},
    queue, runner,
    store::{self, Admission, Row},
    tasks, teardown,
    turn_failures::{self, TurnFailure},
    wake, workflow,
};

mod owner_thread;

#[cfg(test)]
pub(crate) async fn ensure_owner_for_test(
    host: &Arc<dyn Host>,
    task: &Row,
    attempt: &store::Attempt,
) -> HostResult<Option<&'static str>> {
    match owner_thread::ensure_owner(host, task, attempt).await? {
        Some(Provisioned::Waiting(wait)) => Ok(Some(wait.code)),
        Some(Provisioned::Stopped(error)) => Err(error),
        _ => Ok(None),
    }
}

const INSTANCE_TIMEOUT: Duration = Duration::from_hours(2);
const PROVISION: &str = "tasks.provision";
const TURN: &str = "tasks.turn";
const FINISH: &str = "tasks.finish";
const STEP: &str = "tasks.step";
const PARK: &str = "tasks.park";
/// Core clone admission's refusal while the Project's default is creating, refreshing, failed or catching up.
const SEED_IN_FLIGHT: &str = "instance.default_seed_in_flight";

/// The longest `guidance` of a start, in characters.
const GUIDANCE_MAX: usize = 2_000;

/// The optional body of a requested start.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Start {
    /// Steers one more repair round.
    #[serde(default, deserialize_with = "guidance_text")]
    guidance: Option<String>,
}

/// A present `guidance` must be a string: `null` is refused.
fn guidance_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

impl Start {
    pub(crate) fn parse(body: &[u8]) -> HostResult<Self> {
        let mut start = if body.is_empty() {
            Self::default()
        } else {
            serde_json::from_slice(body)
                .map_err(|_| crate::validation("Send an optional guidance string."))?
        };
        if let Some(text) = &mut start.guidance {
            *text = text.trim().to_owned();
            if text.is_empty() || text.chars().count() > GUIDANCE_MAX {
                return Err(crate::validation(format!(
                    "guidance must hold 1 to {GUIDANCE_MAX} characters after trimming."
                )));
            }
        }
        Ok(start)
    }
}

async fn instance_of(task: i64) -> HostResult<Option<i64>> {
    Ok(store::task_instance(task)
        .await?
        .and_then(|b| b.instance_id))
}

/// Before a relay request: the task Instance must hold its own active AI Router credential
/// ([`InstanceCredentials::ready`]). Every turn, the first one of a fresh, reused or recovered start included, goes out
/// only through here, so no agent starts on an Instance that cannot reach its models.
pub(crate) async fn check_dispatch(host: &dyn Host, task: i64) -> HostResult<()> {
    let Some(instance) = instance_of(task).await? else {
        return Ok(());
    };
    InstanceCredentials::ready(host, instance).await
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

/// Validate first starts against the current task. Recovery uses the existing Instance.
pub(crate) async fn check_start(task: &Row, instance: Option<i64>) -> HostResult<()> {
    let publication = if publish_failed(task) {
        workflow::failed_publication(task.id).await?
    } else {
        workflow::FailedPublication::default()
    };
    let check = if tasks::status_of(task)? == TaskStatus::Todo {
        crate::check::command(task.project_id).await?
    } else {
        None
    };
    judge_start(task, instance, check.as_deref(), &publication)
}

fn publish_failed(task: &Row) -> bool {
    task.attention
        .as_ref()
        .is_some_and(|a| a.reason == AttentionReason::PublishFailed)
}

/// [`check_start`] over records already read: the Project's `check` and the workflow's part in a failed publication.
pub(crate) fn judge_start(
    task: &Row,
    instance: Option<i64>,
    check: Option<&str>,
    publication: &workflow::FailedPublication,
) -> HostResult<()> {
    let status = tasks::status_of(task)?;
    if status.active() {
        crate::objective::require(task.objectives.as_deref())?;
        if publish_failed(task) && publication.conflict_round {
            return Err(Refusal::conflict(
                "tasks.not_ready",
                workflow::PUBLISH_CONFLICT_RETRY,
            ));
        }
    }
    if status == TaskStatus::Todo {
        return crate::brief::assert_leaves_backlog(&task.brief, task.objectives.as_deref(), check);
    }
    if (matches!(status, TaskStatus::Running | TaskStatus::Reviewing) && instance.is_some())
        // Resume a failed wake, probe an offline turn, or give unattributed hosted CI to the implementer.
        || (status == TaskStatus::WaitingForReview
            && instance.is_some()
            && (wake::flagged(task) || task.node_offline() || crate::pulls::asked(task)))
    {
        return Ok(());
    }
    // A failed publication outside a conflict round: the start retries it. A conflict round's own retry is
    // `task:resolve-conflicts`, so its `publish_failed` never starts the round's turn here.
    if status == TaskStatus::WaitingForReview
        && instance.is_some()
        && publish_failed(task)
        && publication.retries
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
    /// The task entered `todo`, the Project's default finished refreshing, or the Hub started, while the start
    /// waited.
    Resumed,
    /// The Linux FIFO start worker (`queue::drain_linux`).
    LinuxDrain,
}

/// Whether a Linux capacity refusal should re-wake the FIFO drain worker after committing its wait.
///
/// No-spin invariant:
/// - Non-drain callers (`Requested` and `Resumed` from seed/reconcile) were not yet in
///   `linux_queued_starts()` before `wait_linux_capacity` committed. If a post-commit capacity
///   wakeup ran between reading `before` and commit (`after != before`), its drain missed this
///   row, so re-waking once guarantees a drain pass observes the committed wait.
/// - `LinuxDrain` already runs inside the single `run_linux` worker with this row durable in
///   `linux_queued_starts()`: any concurrent capacity wakeup stores a `Notify` permit that runs
///   a follow-up drain pass automatically, and when no capacity changed it must never re-wake
///   itself.
fn should_rewake_linux_capacity(trigger: Trigger, before: Option<u64>, after: u64) -> bool {
    trigger != Trigger::LinuxDrain && before.is_some_and(|epoch| epoch != after)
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

/// Where a task's Instance runs: on its macOS runner, or on a Linux copy of the Project's default. A manual task's Linux
/// copy of a web-serving Project has a private preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Mac(runner::Runner),
    Linux {
        /// The copy serves a private preview.
        preview: bool,
    },
}

impl Target {
    fn runner(&self) -> Option<&runner::Runner> {
        match self {
            Self::Mac(runner) => Some(runner),
            Self::Linux { .. } => None,
        }
    }

    fn previews(&self) -> bool {
        matches!(self, Self::Linux { preview: true })
    }
}

/// Queues the start of top-level task `task` as it enters `todo`, in the caller's transaction, so no one has to press
/// `task:start`. A move no wait fixes is refused: a runner on an unknown or non-macOS node or in a Project without a `default_branch`. Only an undeclared
/// Project can enter todo with an offline runner. The start begins once the transaction commits, as a resumed start: full slots, a full Linux
/// fleet or a refreshing default make it wait, and any other failure flags `start_failed`.
pub(crate) async fn enter_todo(task: &Row) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    admit_start(&*host, task, StartAdmission::Todo).await?;
    record_start_request(task.id).await?;
    // A task with a blocker that has not resolved waits for it; its blockers' resolution starts it.
    if let dependencies::Gate::Waiting { ids, ended, wait } =
        dependencies::gate(task.id, task.project_id).await?
    {
        dependencies::hold(task, &ids, ended.as_deref(), wait).await?;
        return Ok(());
    }
    let id = task.id;
    laravel::db::after_commit(move || async move {
        // Counted before the spawn, so a settle that follows the commit always sees the start.
        let spawned = Spawned::enter(&starts().await);
        laravel::task::spawn(async move {
            let _spawned = spawned;
            resume_task(host, id, Claim::Wait).await;
        });
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

pub(crate) enum StartAdmission {
    Todo,
    Start,
    Recovery,
}

/// Undeclared Projects may queue an offline Mac. Recovery keeps existing queued work retryable.
pub(crate) async fn admit_start(
    host: &dyn Host,
    task: &Row,
    admission: StartAdmission,
) -> HostResult<()> {
    let project = runner::project(task.project_id).await?;
    if let Target::Mac(runner) = project_target(host, task, &project).await? {
        let admitted = runner::admit(host, &runner, task.project_id).await;
        waitable(&admission, &project, admitted.map(drop))?;
    }
    Ok(())
}

/// Whether an autopilot task of Project `id` could enter todo with the runner `own`, or without one with the Project's.
/// It is judged long before the task exists, so an offline node, which may be back by then, is not refused.
pub(crate) async fn admit_later(
    host: &dyn Host,
    id: i64,
    own: Option<&runner::Runner>,
) -> HostResult<()> {
    let project = runner::project(id).await?;
    if let Some(runner) = project.resolve(own)? {
        let admitted = runner::admit(host, &runner, id).await;
        waitable(&StartAdmission::Recovery, &project, admitted.map(drop))?;
    }
    Ok(())
}

/// Whether a read offers a start that [`admit_start`] would admit, from the page's fleet facts.
pub(crate) fn admits(
    fleet: &TaskPageFacts,
    task: &Row,
    admission: &StartAdmission,
    project: &runner::Project,
) -> bool {
    let facts = fleet.projects.iter().find(|p| p.id == task.project_id);
    let admitted = project
        .resolve(task.runner.as_ref())
        .map(|runner| target_of(runner, task, facts))
        .and_then(|target| match target {
            Target::Mac(runner) => {
                let hint = fleet.nodes.iter().find(|node| runner.hints(node));
                let judged = runner::judge(&runner, task.project_id, &fleet.nodes, hint, facts);
                waitable(admission, project, judged)
            }
            Target::Linux { .. } => Ok(()),
        });
    admitted.is_ok()
}

fn waitable(
    admission: &StartAdmission,
    project: &runner::Project,
    admitted: HostResult<()>,
) -> HostResult<()> {
    let may_wait = match admission {
        StartAdmission::Todo => project.execution.is_none(),
        StartAdmission::Start => false,
        StartAdmission::Recovery => true,
    };
    match admitted {
        Err(refusal) if may_wait && refusal.code == runner::NODE_UNAVAILABLE => Ok(()),
        admitted => admitted,
    }
}

/// Record intent once. Neither a draft nor a blocked task owns a provisioning reservation. A new request may move off a
/// failed node once, whatever an earlier one did.
pub(crate) async fn record_start_request(id: i64) -> HostResult<()> {
    if request_again(id).await? {
        failover::clear(id).await?;
    }
    Ok(())
}

/// Requests the start unless it already is. Answers whether it was not.
async fn request_again(id: i64) -> HostResult<bool> {
    match store::start_record(id).await? {
        None => store::enqueue(id, &instance_name(id), Utc::now()).await?,
        Some(binding) if !binding.requested => store::request_start(id, Utc::now()).await?,
        Some(_) => return Ok(false),
    }
    Ok(true)
}

/// Keep a malformed saved task actionable without interrupting recovery of the rest of the queue.
pub(crate) async fn ready_to_queue(task: &Row) -> HostResult<bool> {
    match tasks::check_todo(task).await {
        Ok(()) => Ok(true),
        Err(error) if error.status == 422 => {
            store::flag(
                task.id,
                AttentionReason::StartFailed,
                Some(&error.message),
                Utc::now(),
            )
            .await?;
            tasks::publish(tasks::UPDATED, task.id).await?;
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

fn instance_name(id: i64) -> String {
    format!("task-{id}-{}", uuid::Uuid::new_v4().simple())
}

/// Waits until every queued start spawned so far has begun its `tasks.provision` Operation or found nothing to start.
pub(crate) async fn starts_settled() {
    let starts = starts().await;
    // The sender lives in the state this call holds, so the channel never closes.
    let _ = starts
        .spawned
        .subscribe()
        .wait_for(|spawned| *spawned == 0)
        .await;
}

/// Runs `work` in the background, counted as a queued start until it ends, so [`starts_settled`] waits for it.
pub(crate) async fn spawn_counted(work: impl Future<Output = ()> + Send + 'static) {
    let spawned = Spawned::enter(&starts().await);
    laravel::task::spawn(async move {
        let _spawned = spawned;
        work.await;
    });
}

/// The Hub's start: queues every top-level `todo` task whose start is not queued, oldest ready first, so a task
/// that entered `todo` just before a restart still starts. The resume that follows starts it. A task no wait can start
/// (a legacy one whose runner node is gone) is flagged `start_failed` instead, and its unused reservation goes.
pub(crate) async fn queue_unqueued(host: &dyn Host) -> HostResult<()> {
    tasks::transaction(async {
        for task in store::unqueued_todo().await? {
            let Some(row) = store::get(task).await? else {
                continue;
            };
            if !ready_to_queue(&row).await? {
                continue;
            }
            match admit_start(host, &row, StartAdmission::Recovery).await {
                Ok(()) => record_start_request(task).await?,
                Err(refusal) if refusal.status < 500 => {
                    if let Some(binding) = store::task_instance(task).await? {
                        release_refused(host, task, row.project_id, &binding.name, None).await?;
                    }
                    store::flag(
                        task,
                        AttentionReason::StartFailed,
                        Some(&refusal.message),
                        Utc::now(),
                    )
                    .await?;
                    tasks::publish(tasks::UPDATED, task).await?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    })
    .await
}

/// The task's target before it has an Instance.
pub(crate) async fn target(host: &dyn Host, task: &Row) -> HostResult<Target> {
    project_target(host, task, &runner::project(task.project_id).await?).await
}

async fn project_target(
    host: &dyn Host,
    task: &Row,
    project: &runner::Project,
) -> HostResult<Target> {
    let runner = project.resolve(task.runner.as_ref())?;
    let facts = if runner.is_none() && task.mode.is_manual() {
        host.project_by_id(task.project_id).await?
    } else {
        None
    };
    Ok(target_of(runner, task, facts.as_ref()))
}

/// `project` decides only whether a manual task's Linux copy has a preview.
fn target_of(runner: Option<runner::Runner>, task: &Row, project: Option<&ProjectFacts>) -> Target {
    match runner {
        Some(runner) => Target::Mac(runner),
        None => Target::Linux {
            preview: task.mode.is_manual() && project.is_some_and(|p| p.serves_web),
        },
    }
}

pub(crate) async fn start(
    host: Arc<dyn Host>,
    id: i64,
    start: Start,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    let binding = store::start_record(id).await?;
    let instance = binding.as_ref().and_then(|i| i.instance_id);
    // First, so a task at a gate is told about its gate, not about its status.
    workflow::gate::refuse_start(&task).await?;
    check_start(&task, instance).await?;
    // Refused before anything below clears a retry or starts the Operation.
    workflow::check_guidance(&task, start.guidance.as_deref()).await?;
    // A task that already has its Instance no longer needs its runner node to take a new one.
    if instance.is_none() {
        admit_start(&*host, &task, StartAdmission::Start).await?;
    }
    // Keep any suppressed failure silent until this start hands off to a durable wait, wake, retry or stop.
    let recovery = crate::deliveries::recovering(id).await;
    // The manual resume verb takes over from any automatic retry, with a fresh budget for a failure that follows.
    crate::retries::clear(id).await?;
    // Only a start request that ended is replaced: one that still waits keeps its failed node excluded.
    if instance.is_none() && binding.is_none_or(|binding| !binding.requested) {
        failover::clear(id).await?;
    }
    let worker = Arc::clone(&host);
    let result = host
        .start_operation_with_input(
            PROVISION,
            crate::operation_input(id),
            lock,
            Box::pin(async move {
                let outcome = attempt(
                    &worker,
                    id,
                    task.created_at,
                    start.guidance,
                    Trigger::Requested,
                    None,
                )
                .await;
                drop(recovery);
                if let Err(error) = tasks::transaction(crate::deliveries::observe(id)).await {
                    tracing::warn!(
                        task = id,
                        code = error.code,
                        "Could not observe task after start"
                    );
                }
                OperationOutput::new(outcome?)
            }),
        )
        .await;
    if result.is_err()
        && let Err(error) = tasks::transaction(crate::deliveries::observe(id)).await
    {
        tracing::warn!(
            task = id,
            code = error.code,
            "Could not observe task after start refusal"
        );
    }
    result
}

pub(crate) async fn turn(
    host: Arc<dyn Host>,
    id: i64,
    input: workflow::InteractiveTurnInput,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    workflow::check_interactive_turn(&*host, &task, &input).await?;
    let worker = Arc::clone(&host);
    host.start_operation_with_input(
        TURN,
        crate::operation_input(id),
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
    input: workflow::InteractiveFinishInput,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    workflow::check_interactive_finish(&*host, &task, &input).await?;
    let worker = Arc::clone(&host);
    host.start_operation_with_input(
        FINISH,
        crate::operation_input(id),
        lock,
        Box::pin(async move {
            OperationOutput::new(workflow::interactive_finish(&worker, id, input).await?)
        }),
    )
    .await
}

/// `task:step`: takes a manual task's next step from its gate.
pub(crate) async fn step(
    host: Arc<dyn Host>,
    id: i64,
    input: workflow::gate::StepInput,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    workflow::gate::check_step(&*host, &task, &input).await?;
    let worker = Arc::clone(&host);
    host.start_operation_with_input(
        STEP,
        crate::operation_input(id),
        lock,
        Box::pin(
            async move { OperationOutput::new(workflow::gate::step(&worker, id, input).await?) },
        ),
    )
    .await
}

/// The output of a `tasks.park` Operation.
#[derive(Debug, Serialize)]
struct ParkOutcome {
    task_id: i64,
    instance_id: i64,
}

/// `task:park`: puts an idle manual task's awake task instance to sleep. The task lock goes before the Operation runs: a
/// park takes it only to record the sleep, as nothing waits on a node with it.
pub(crate) async fn park(
    host: Arc<dyn Host>,
    id: i64,
    reason: Option<String>,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    workflow::gate::check_park(&*host, &task).await?;
    let parking = host.try_lock(SLUG, &format!("park:{id}"))?;
    drop(lock);
    let worker = Arc::clone(&host);
    host.start_operation_with_input(
        PARK,
        crate::operation_input(id),
        parking,
        Box::pin(async move {
            let instance = crate::park::asked(&worker, id).await?;
            tasks::transaction(workflow::gate::record_park(id, reason.as_deref())).await?;
            crate::owner::resume_free(&worker).await?;
            OperationOutput::new(ParkOutcome {
                task_id: id,
                instance_id: instance,
            })
        }),
    )
    .await
}

/// How a resume claims its task's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    /// Waits for a start, cancel or complete that holds the task, then reads the task again.
    Wait,
    /// Skips a task another caller holds: that caller settles it. For Hub start and switch changes, which must
    /// not wait on a task.
    Try,
}

/// The application's resume workers, and its queued starts that have not begun.
pub(crate) struct Starts {
    /// Tasks with a resume worker, and whether a signal came after the worker last read its task.
    workers: Mutex<HashMap<i64, bool>>,
    /// Queued starts spawned after their commit whose resume has not yet begun its Operation.
    spawned: tokio::sync::watch::Sender<usize>,
    /// The starts that hold their owner's slot while core decides on their copy.
    owner_claims: Arc<crate::owner::Claims>,
}

impl Default for Starts {
    fn default() -> Self {
        Self {
            workers: Mutex::default(),
            spawned: tokio::sync::watch::Sender::new(0),
            owner_claims: Arc::default(),
        }
    }
}

impl Starts {
    fn workers(&self) -> std::sync::MutexGuard<'_, HashMap<i64, bool>> {
        self.workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

static FALLBACK_STARTS: LazyLock<Arc<Starts>> = LazyLock::new(Arc::default);

async fn starts() -> Arc<Starts> {
    laravel::resolve::<Starts>()
        .await
        .map_or_else(|_| Arc::clone(&FALLBACK_STARTS), Into::into)
}

pub(crate) async fn owner_claims() -> Arc<crate::owner::Claims> {
    Arc::clone(&starts().await.owner_claims)
}

/// A spawned start counted until its resume has begun, even when its future drops first.
struct Spawned(Arc<Starts>);

impl Spawned {
    fn enter(starts: &Arc<Starts>) -> Self {
        starts.spawned.send_modify(|spawned| *spawned += 1);
        Self(Arc::clone(starts))
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        self.0.spawned.send_modify(|spawned| *spawned -= 1);
    }
}

/// The one resume worker of a task. Dropping it, even mid-await, lets the next signal start a new worker.
struct Worker {
    starts: Arc<Starts>,
    task: i64,
}

impl Worker {
    /// Claims the task's worker, or tells the running worker to read the task again once more.
    fn claim(starts: Arc<Starts>, task: i64) -> Option<Self> {
        let mut workers = starts.workers();
        if let Some(again) = workers.get_mut(&task) {
            *again = true;
            return None;
        }
        workers.insert(task, false);
        drop(workers);
        Some(Self { starts, task })
    }

    /// Marks the task as read: a signal from here on needs another round.
    fn reading(&self) {
        if let Some(again) = self.starts.workers().get_mut(&self.task) {
            *again = false;
        }
    }

    /// Whether a signal came after the last read.
    fn again(&self) -> bool {
        self.starts
            .workers()
            .get(&self.task)
            .copied()
            .unwrap_or(false)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.starts.workers().remove(&self.task);
    }
}

/// Resumes the requested starts of one Project, or of every Project. Each resume starts a new `tasks.provision`
/// Operation; this returns once each task's worker has read the task after the last signal it received.
pub(crate) async fn resume_waiting(
    host: &Arc<dyn Host>,
    project: Option<i64>,
    claim: Claim,
) -> HostResult<()> {
    // One at a time, oldest ready first: each resume waits only for core's admission decision, so an older start
    // takes a free slot before a newer one asks.
    for id in store::requested_starts(project).await? {
        resume_task(Arc::clone(host), id, claim).await;
    }
    Ok(())
}

pub(crate) async fn resume_task(host: Arc<dyn Host>, id: i64, claim: Claim) {
    let Some(worker) = Worker::claim(starts().await, id) else {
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
    let id = worker.task;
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
    let requested = store::start_record(id)
        .await?
        .is_some_and(|binding| binding.requested && binding.instance_id.is_none());
    if !requested || tasks::status_of(&task)? != TaskStatus::Todo {
        return Ok(());
    }
    // A start whose blockers have not all completed, or whose owner runs another task, waits with no Operation.
    if dependencies::held(&host, id).await? || crate::owner::held(&host, id).await? {
        return Ok(());
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    start_resumed(&host, lock, id, Trigger::Resumed, Some(tx)).await?;
    let _ = rx.await;
    Ok(())
}

/// Starts the provisioning attempt of a resumed or queued start, holding the task's lock until it ends. It is the same
/// Operation as a requested start, so a resumed one records its `waiting` or started result too.
async fn start_resumed(
    host: &Arc<dyn Host>,
    lock: HostLock,
    id: i64,
    trigger: Trigger,
    admitted: Option<tokio::sync::oneshot::Sender<()>>,
) -> HostResult<()> {
    let created_at = group(id).await?.created_at;
    let worker = Arc::clone(host);
    host.start_operation_with_input(
        PROVISION,
        crate::operation_input(id),
        lock,
        Box::pin(async move {
            OperationOutput::new(attempt(&worker, id, created_at, None, trigger, admitted).await?)
        }),
    )
    .await?;
    Ok(())
}

/// Starts a queued macOS start the Mac FIFO just gave a slot ([`queue`]). It waits for any start or cancel that holds
/// the task, then reads the task again: a start cancelled meanwhile has no reservation any more and is skipped.
pub(crate) async fn start_queued(host: &Arc<dyn Host>, id: i64) -> HostResult<()> {
    let lock = host.lock(SLUG, &id.to_string()).await?;
    // A start whose blockers have not all completed, or whose owner runs another task, gives its slot back and waits.
    if dependencies::held(host, id).await? || crate::owner::held(host, id).await? {
        return Ok(());
    }
    let binding = store::start_record(id).await?;
    let todo = match store::get(id).await? {
        Some(task) => tasks::status_of(&task)? == TaskStatus::Todo,
        None => false,
    };
    let startable = todo
        && binding.as_ref().is_some_and(|binding| {
            binding.requested
                && binding.instance_id.is_none()
                && (binding.slot_held
                    || binding
                        .waiting
                        .as_ref()
                        .is_some_and(|wait| wait.code == INSTANCE_VM_LIMIT_REACHED))
        });
    if !startable {
        // A task that already has its Instance (a manual start cloned it meanwhile) keeps the slot its VM holds.
        if binding.is_some_and(|binding| binding.instance_id.is_none()) {
            tasks::transaction(async { Ok(store::drop_slot(id).await?) }).await?;
        }
        return Ok(());
    }
    start_resumed(host, lock, id, Trigger::Resumed, None).await
}

/// Whether core would make the queued Linux start `id` wait now: read only, with no Operation. A free slot elsewhere
/// cannot advance a wait, so core decides from the start's own copy or its Project's nodes. While the default's seed is in
/// flight the start keeps its place too, because the seed's end wakes this queue. A changed runner and other refusals need
/// the normal attempt.
pub(crate) async fn linux_start_waits(host: &Arc<dyn Host>, id: i64) -> HostResult<bool> {
    let (Some(task), Some(binding)) = (store::get(id).await?, store::start_record(id).await?)
    else {
        return Ok(false);
    };
    if !matches!(target(&**host, &task).await, Ok(Target::Linux { .. })) {
        return Ok(false);
    }
    let excluded = failover::excluded_node(id).await?;
    let placed = host
        .check_linux_task_placement(task.project_id, &binding.name, excluded.as_deref())
        .await;
    Ok(placed
        .is_err_and(|error| matches!(error.code, INSTANCE_TASK_CAPACITY_REACHED | SEED_IN_FLIGHT))
        && check_start(&task, None).await.is_ok()
        && matches!(
            dependencies::gate(id, task.project_id).await,
            Ok(dependencies::Gate::Clear)
        ))
}

/// Starts one waiting Linux task from the FIFO capacity queue ([`queue`]). Awaits only the core
/// admission decision (never the container build) so the FIFO worker preserves strict admission
/// order without head-of-line blocking later tasks. Answers whether the start keeps its place without an attempt. A task
/// whose holder removes its copy is left to that holder ([`queue::removing`]).
pub(crate) async fn start_linux_queued(host: &Arc<dyn Host>, id: i64) -> HostResult<bool> {
    let lock = tokio::select! {
        biased;
        () = queue::removal_begins(id) => return Ok(false),
        lock = host.lock(SLUG, &id.to_string()) => lock?,
    };
    // A start whose blockers have not all completed, or whose owner runs another task, leaves the queue and waits.
    if dependencies::held(host, id).await? || crate::owner::held(host, id).await? {
        return Ok(false);
    }
    let Some(task) = store::get(id).await? else {
        return Ok(false);
    };
    let Some(binding) = store::start_record(id).await? else {
        return Ok(false);
    };
    if tasks::status_of(&task)? != TaskStatus::Todo
        || !binding.requested
        || binding.instance_id.is_some()
        || binding.host.is_some()
        || binding
            .waiting
            .as_ref()
            .is_none_or(|wait| wait.code != INSTANCE_TASK_CAPACITY_REACHED)
    {
        return Ok(false);
    }
    if linux_start_waits(host, id).await? {
        return Ok(true);
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    start_resumed(host, lock, id, Trigger::LinuxDrain, Some(tx)).await?;
    // The attempt goes on without the worker once it removes a failed copy, before core admitted another.
    tokio::select! {
        biased;
        _ = rx => {}
        () = queue::removal_begins(id) => {}
    }
    Ok(false)
}

/// Releases the Linux FIFO drain handoff once core admission has either admitted the clone or
/// committed the task's updated waiting/failed state.
struct AdmissionSignal {
    decided: Option<tokio::sync::oneshot::Sender<()>>,
    /// Holds the owner's slot until then.
    owner: Option<crate::owner::Claim>,
}

impl AdmissionSignal {
    fn signal(&mut self) {
        self.owner = None;
        if let Some(tx) = self.decided.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for AdmissionSignal {
    fn drop(&mut self) {
        self.signal();
    }
}

/// One provisioning attempt. One that ends without the task's Instance held its owner's slot in
/// vain, or never took it, so the owner's other waiting tasks are looked at again.
async fn attempt(
    host: &Arc<dyn Host>,
    id: i64,
    created_at: chrono::DateTime<Utc>,
    guidance: Option<String>,
    trigger: Trigger,
    admitted: Option<tokio::sync::oneshot::Sender<()>>,
) -> HostResult<Outcome> {
    let outcome = Box::pin(attempt_admission(
        host, id, created_at, guidance, trigger, admitted,
    ))
    .await;
    if !matches!(outcome, Ok(Outcome::Started { .. })) {
        crate::owner::released(host, id).await;
    }
    outcome
}

/// The work of [`attempt`]. A refusal because the default is not ready or Linux capacity is full records the wait; any other failure ends it. A resumed start's transient failure waits for an automatic retry
/// ([`crate::retries`]); no other is retried.
async fn attempt_admission(
    host: &Arc<dyn Host>,
    id: i64,
    created_at: chrono::DateTime<Utc>,
    guidance: Option<String>,
    trigger: Trigger,
    admitted: Option<tokio::sync::oneshot::Sender<()>>,
) -> HostResult<Outcome> {
    let mut admitted = AdmissionSignal {
        decided: admitted,
        owner: None,
    };
    // Check identity before taking ownership (a deleted task's ID can be reused), then read
    // again inside admission so an edit or a withdrawn request cannot launch stale work.
    let current_start = async || {
        let task = store::get(id).await?.ok_or_else(superseded)?;
        if task.created_at != created_at || task.parent_id.is_some() {
            return Err(superseded());
        }
        let binding = store::start_record(id).await?;
        if trigger != Trigger::Requested && !binding.as_ref().is_some_and(|b| b.requested) {
            return Err(superseded());
        }
        Ok((task, binding))
    };
    // Commit ownership of an existing reservation before any fallible admission checks.
    // Their rollback must leave end_wait a valid fence for the failure and any retry.
    let mut owner = tasks::transaction(async {
        let (_, binding) = current_start().await?;
        Ok(if binding.is_some_and(|b| b.reserved) {
            Owner::Claimed(store::claim_attempt(id).await?.ok_or_else(superseded)?)
        } else {
            Owner::Unclaimed
        })
    })
    .await?;
    let result = async {
        let (held, new_claim) = tasks::transaction(async {
            let (task, binding) = current_start().await?;
            if let Owner::Claimed(attempt) = &owner {
                if !store::fence(id, attempt).await? {
                    return Err(superseded());
                }
            } else if binding.as_ref().is_some_and(|b| b.reserved) {
                return Err(superseded());
            }
            check_start(&task, binding.as_ref().and_then(|b| b.instance_id)).await?;
            let mut waited = false;
            // Blocker changes and content edits can commit until this very transaction.
            if tasks::status_of(&task)? == TaskStatus::Todo {
                match dependencies::gate(id, task.project_id).await? {
                    dependencies::Gate::Waiting { ids, ended, wait } => {
                        let wait = dependencies::hold(&task, &ids, ended.as_deref(), wait).await?;
                        return Ok((Some((dependencies::BLOCKED, wait)), None));
                    }
                    dependencies::Gate::Unverifiable(message) => {
                        return Err(dependencies::unverified(message));
                    }
                    dependencies::Gate::Clear => {}
                }
                if task.owner.is_some() {
                    if binding.is_none() {
                        record_start_request(id).await?;
                    }
                    if let Some(wait) = crate::owner::hold(&task).await? {
                        return Ok((Some((crate::owner::BUSY, wait)), None));
                    }
                }
                // Also without an owner: one can be bound while core decides.
                admitted.owner = Some(crate::owner::claim(id).await);
                let binding = store::start_record(id).await?;
                waited = binding
                    .as_ref()
                    .and_then(|b| b.waiting.as_ref())
                    .is_some_and(|w| {
                        matches!(w.code.as_str(), dependencies::BLOCKED | crate::owner::BUSY)
                    });
                if waited {
                    store::clear_wait(id).await?;
                }
                if binding.is_none() {
                    store::reserve_instance(id, &instance_name(id)).await?;
                } else if binding.is_some_and(|b| !b.reserved) {
                    store::reserve_queued(id).await?;
                }
            }
            // Only a new reservation needs a claim here. Keep the existing generation.
            let new_claim = if matches!(owner, Owner::Unclaimed) {
                Some(store::claim_attempt(id).await?.ok_or_else(superseded)?)
            } else {
                None
            };
            // Only the reservation and its claim take the start out of its owner's queue, so the owner is told after both.
            if waited {
                tasks::publish(tasks::UPDATED, id).await?;
            } else {
                crate::deliveries::observe(id).await?;
            }
            Ok((None, new_claim))
        })
        .await?;
        if let Some((code, (message, freed))) = held {
            if freed.is_some() {
                queue::wake(host).await;
            }
            return Ok(Provisioned::Waiting(WaitingView { code, message }));
        }
        if let Some(claim) = new_claim {
            owner = Owner::Claimed(claim);
        }
        Box::pin(provision(host, id, trigger, &mut admitted, &mut owner)).await
    }
    .await;
    match result {
        Ok(Provisioned::Instance(instance, attempt)) => {
            admitted.signal();
            if let Err(error) = workflow::start(host, id, &attempt, guidance.as_deref()).await {
                if error.code == ATTEMPT_SUPERSEDED {
                    return Err(error);
                }
                // The copy is ready; the implementer's first turn is what failed.
                turn_failed(id, &attempt, trigger, &error).await?;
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
        Ok(Provisioned::Waiting(waiting)) => {
            admitted.signal();
            Ok(Outcome::Waiting {
                task_id: id,
                waiting,
            })
        }
        // The start cannot move off its failed node, or failed there too: only a person starts it again.
        Ok(Provisioned::Stopped(error)) => {
            let end = Ending::Stopped(&**host);
            end_wait(id, created_at, &owner, end, &error, None).await?;
            admitted.signal();
            Err(error)
        }
        // A newer attempt or a cancel took the start: this attempt ends without a side effect.
        Err(error) if error.code == ATTEMPT_SUPERSEDED => {
            admitted.signal();
            Err(error)
        }
        Err(error) => {
            let retry = match trigger {
                Trigger::Requested => None,
                Trigger::Resumed | Trigger::LinuxDrain => start_retry(&**host, id, &error).await?,
            };
            let end = match trigger {
                Trigger::Requested => Ending::Caller,
                Trigger::Resumed | Trigger::LinuxDrain => Ending::Flagged,
            };
            end_wait(id, created_at, &owner, end, &error, retry).await?;
            admitted.signal();
            Err(error)
        }
    }
}

/// What a provisioning attempt holds of the task's start, for the writes its failure makes.
#[derive(Debug, Clone, Default)]
enum Owner {
    /// No reservation existed to claim: the attempt failed before it reserved the task's name.
    #[default]
    Unclaimed,
    /// The attempt owns the start while this claim still matches.
    Claimed(store::Attempt),
    /// The attempt that owned the start gave its reservation back itself, after core refused its copy before any
    /// Instance existed. Its failure still ends the request, flags and retries, unless a newer start reserved the name
    /// again since.
    Released,
}

/// The refusal of a provisioning attempt whose task start a newer attempt or a cancel took over. The attempt stops
/// there and changes nothing.
pub(crate) const ATTEMPT_SUPERSEDED: &str = "tasks.attempt_superseded";

pub(crate) fn superseded() -> Refusal {
    Refusal::conflict(
        ATTEMPT_SUPERSEDED,
        "A newer start attempt or a cancel took over this task's start; this attempt changed nothing.",
    )
}

/// Runs `work` in one transaction only while `attempt` still owns the task's start: the ownership check comes first and
/// holds the write lock, so a stale attempt's `work` never commits any of its writes.
async fn fenced<T: Send>(
    id: i64,
    attempt: &store::Attempt,
    work: impl Future<Output = HostResult<T>> + Send,
) -> HostResult<T> {
    // Boxed, so the check adds no copy of a large `work` to every caller's future.
    let work = Box::pin(work);
    tasks::transaction(async {
        if !store::fence(id, attempt).await? {
            return Err(superseded());
        }
        work.await
    })
    .await
}

/// Refuses with [`ATTEMPT_SUPERSEDED`] unless `attempt` still owns the task's start, before a step outside the database
/// (a clone, a failed copy's removal) that a stale attempt must not take.
async fn still_owns(id: i64, attempt: &store::Attempt) -> HostResult<()> {
    fenced(id, attempt, async { Ok(()) }).await
}

/// A resumed start's failure that a later attempt may fix, and the node whose agent's return pulls the retry forward.
#[derive(Debug)]
struct StartRetry {
    node: Option<String>,
}

/// Whether a resumed start's failure is transient: a macOS runner node that is offline (core refuses its copy at once,
/// so the runner's own admission tells), or a `5xx` refusal. A `4xx` configuration or validation refusal, such as an
/// unknown node, a template core refused or a Project without a `default_branch`, waits for its operator.
async fn start_retry(host: &dyn Host, id: i64, error: &Refusal) -> HostResult<Option<StartRetry>> {
    let Some(task) = store::get(id).await? else {
        return Ok(None);
    };
    let Ok(target) = target(host, &task).await else {
        return Ok(None);
    };
    Ok(match target {
        Target::Mac(runner) => {
            let transient = match runner::admit(host, &runner, task.project_id).await {
                Ok(_) => error.code == runner::NODE_UNAVAILABLE || error.status >= 500,
                Err(refusal) => refusal.code == runner::NODE_UNAVAILABLE,
            };
            // The return of the hinted node pulls the retry forward, and of no other one with its name.
            let hinted = match &runner.hint_node {
                Some(name) if transient => host.node(name).await?,
                _ => None,
            };
            transient.then(|| StartRetry {
                node: hinted
                    .filter(|node| runner.hints(node))
                    .map(|node| node.name),
            })
        }
        Target::Linux { .. } => (error.status >= 500).then_some(StartRetry { node: None }),
    })
}

/// The automatic retry of a resumed start that failed ([`crate::retries`]): the start is requested again and resumes
/// as a waiting start does, once the task lock is free; a refused macOS copy's reservation is made again. Its failure
/// flags and records again.
pub(crate) async fn retry_start(host: &Arc<dyn Host>, id: i64) -> HostResult<()> {
    tasks::transaction(async {
        let task = group(id).await?;
        check_start(&task, None).await?;
        // The same start request goes on, so a move off its failed node stays spent.
        request_again(id).await
    })
    .await?;
    resume_task(Arc::clone(host), id, Claim::Wait).await;
    Ok(())
}

/// A resumed start whose copy is ready but whose first implementer turn could not be handed off: the task needs
/// attention for the turn, not the start. A requested start reports it to its caller, who retries with `task:start`.
async fn turn_failed(
    id: i64,
    attempt: &store::Attempt,
    trigger: Trigger,
    error: &Refusal,
) -> HostResult<()> {
    if trigger == Trigger::Requested
        || matches!(error.code, "tasks.node_offline" | "tasks.instance_waking")
    {
        return Ok(());
    }
    fenced(id, attempt, async {
        if store::flag(
            id,
            AttentionReason::TurnFailed,
            Some(&error.message),
            Utc::now(),
        )
        .await?
        {
            turn_failures::flagged(id, None, &TurnFailure::dispatch(error), Utc::now()).await?;
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await
}

/// How a failed start ends.
#[derive(Clone, Copy)]
enum Ending<'a> {
    /// Only the caller of `task:start` learns of it, from its Operation.
    Caller,
    /// The task needs attention.
    Flagged,
    /// The task needs attention, and no start follows by itself ([`Provisioned::Stopped`]). When core has no copy under
    /// the reserved name, the reservation goes too, so the task is configurable again.
    Stopped(&'a dyn Host),
}

/// Ends the request after a failure that waiting cannot fix. A resumed start has no caller, so the task needs
/// attention, as does one that cannot move off its failed node. Only the attempt that still owns the start ends it,
/// flags the task or schedules its retry.
async fn end_wait(
    id: i64,
    created_at: chrono::DateTime<Utc>,
    owner: &Owner,
    end: Ending<'_>,
    error: &Refusal,
    retry: Option<StartRetry>,
) -> HostResult<()> {
    let work = Box::pin(async {
        let mut changed = store::end_request(id).await?;
        if let Ending::Flagged | Ending::Stopped(_) = end {
            changed |= store::flag(
                id,
                AttentionReason::StartFailed,
                Some(&error.message),
                Utc::now(),
            )
            .await?;
        }
        match &retry {
            Some(retry) => {
                crate::retries::record(
                    id,
                    crate::retries::RetryKind::Start,
                    &error.message,
                    retry.node.as_deref(),
                )
                .await?;
            }
            // A failure no wait fixes ends any retry the start waited for.
            None => crate::retries::done(id, crate::retries::RetryKind::Start).await?,
        }
        if let Ending::Stopped(host) = end
            && let Some(task) = store::get(id).await?
            && let Some(binding) = store::start_record(id).await?
            && host
                .instance_named(task.project_id, &binding.name)
                .await?
                .is_none()
        {
            changed |= store::release_reservation(id).await?;
        }
        if changed {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    });
    match owner {
        Owner::Claimed(attempt) => fenced(id, attempt, work).await,
        Owner::Released | Owner::Unclaimed => {
            tasks::transaction(async {
                if store::get(id)
                    .await?
                    .is_none_or(|task| task.created_at != created_at)
                    || store::task_instance(id).await?.is_some()
                {
                    return Err(superseded());
                }
                work.await
            })
            .await
        }
    }
}

enum Provisioned {
    /// The task's Instance, and the attempt that still owns the start, for the first turn's handoff.
    Instance(i64, store::Attempt),
    Waiting(WaitingView),
    /// The start is over: its copy failed on a confirmed node or provisioning failure and cannot take another, or took it
    /// and failed again. No automatic retry follows, and the task needs attention with this evidence.
    Stopped(Refusal),
}

async fn provision(
    host: &Arc<dyn Host>,
    id: i64,
    trigger: Trigger,
    admitted: &mut AdmissionSignal,
    owner: &mut Owner,
) -> HostResult<Provisioned> {
    let Owner::Claimed(attempt) = owner else {
        return Err(superseded());
    };
    let attempt = attempt.clone();
    let (task, binding, target, attempt, freed) = tasks::transaction(async {
        if !store::fence(id, &attempt).await? {
            return Err(superseded());
        }
        let task = group(id).await?;
        let mut binding = store::task_instance(id).await?.ok_or_else(superseded)?;
        check_start(&task, binding.instance_id).await?;
        // A task that already has its Instance keeps it, whatever its runner configuration says now.
        let target = if binding.instance_id.is_none() {
            target(&**host, &task).await
        } else {
            Ok(
                match crate::workflow::store::provisioned_runner(task.id).await? {
                    Some(runner) => Target::Mac(runner),
                    None => target_of(
                        None,
                        &task,
                        host.project_by_id(task.project_id).await?.as_ref(),
                    ),
                },
            )
        };
        // A terminal refusal invalidates even a dependency wait that never chose a host.
        // A valid new target only needs to give back a Mac placement it no longer uses.
        let obsolete = match &target {
            Err(error) => error.status < 500,
            Ok(target) => {
                target.runner().is_none()
                    && (binding.host.is_some()
                        || binding
                            .waiting
                            .as_ref()
                            .is_some_and(|wait| wait.code == INSTANCE_VM_LIMIT_REACHED))
            }
        };
        let mut freed = None;
        if binding.instance_id.is_none() && obsolete {
            // Under the attempt fence, only an unused name can be released or moved.
            if host
                .instance_named(task.project_id, &binding.name)
                .await?
                .is_some()
            {
                return Err(reserved_mismatch(&binding.name));
            }
            freed = binding.host.take();
            if target.is_err() {
                store::release_reservation(id).await?;
            } else {
                store::clear_vm_placement(id).await?;
                binding.slot_held = false;
                binding.waiting = None;
            }
            tasks::publish(tasks::UPDATED, id).await?;
        } else if let Err(error) = target {
            return Err(error);
        }
        if trigger == Trigger::Requested && binding.instance_id.is_none() && target.is_ok() {
            store::request_start(id, Utc::now()).await?;
        }
        Ok((task, binding, target, attempt, freed))
    })
    .await?;
    if freed.is_some() {
        queue::wake(host).await;
    }
    let target = target.inspect_err(|_| *owner = Owner::Released)?;
    let project = task.project_id;
    *owner = Owner::Claimed(attempt.clone());
    let runner = target.runner();
    if let Some(instance) = binding.instance_id {
        if host
            .instance(instance)
            .await?
            .is_some_and(|i| i.status == "active")
        {
            return Ok(Provisioned::Instance(instance, attempt));
        }
        return Err(Refusal::conflict(
            "tasks.instance_unavailable",
            "The provisioned task Instance is no longer active.",
        ));
    }
    // A role model that cannot be resolved now stops the start before it clones anything.
    crate::roles::required_models(&**host, id, project).await?;
    // A copy an interrupted or superseded attempt already made under the reserved name is recovered, not cloned again.
    let reserved = probe(&**host, &task, &binding, &target).await?;
    if let Reserved::Active(instance) = reserved {
        if let Some(wait) = owner_thread::ensure_owner(host, &task, &attempt).await? {
            return Ok(wait);
        }
        fenced(id, &attempt, async {
            if store::clear_wait(id).await? {
                tasks::publish(tasks::UPDATED, id).await?;
            }
            Ok(())
        })
        .await?;
        admitted.signal();
        return ready(
            host,
            id,
            ActiveCopy {
                instance,
                runner: None,
            },
            attempt,
            owner,
        )
        .await;
    }
    if runner.is_none() {
        // A copy that failed while no attempt watched it, or a move a restart cut off. A failure older than this request
        // retries in place, as the request asked.
        let requested_at = store::task_instance(id).await?.and_then(|b| b.requested_at);
        let outcome = fail_over(
            host,
            FailedStart {
                id,
                project,
                name: &binding.name,
                attempt: &attempt,
            },
            Seen::Found { requested_at },
        )
        .await?;
        if let Some(outcome) = outcome {
            return Ok(outcome);
        }
    }
    let elsewhere = match runner {
        None => failover::excluded_node(id)
            .await?
            .map(|node| elsewhere(id, node, &attempt)),
        Some(_) => None,
    };
    let mac_epoch = if runner.is_some() {
        queue::mac_epoch().await
    } else {
        0
    };
    let mut placement = if let Some(runner) = runner {
        let (admission, drain) =
            admit_slot(&**host, &task, &binding, &attempt, runner, reserved).await?;
        if drain {
            queue::redrain(host).await;
        }
        match admission {
            SlotAdmission::Admitted(node) => Some(runner.target(node)),
            SlotAdmission::Waiting(waiting) => return Ok(Provisioned::Waiting(waiting)),
            SlotAdmission::Released(refusal) => {
                *owner = Owner::Released;
                if binding.host.is_some() {
                    queue::wake(host).await;
                }
                return Err(refusal);
            }
        }
    } else {
        None
    };
    let name = binding.name;
    // Preserve FIFO within each priority group when Linux task starts are already queued: a requested or
    // resumed start (such as one a task entering `todo` queued) enqueues behind existing waiters
    // and wakes the single drain worker immediately. The drain pass tries older
    // waiters first and, if they belong to full Projects, admits this start in the same pass
    // without cross-project head-of-line blocking.
    if runner.is_none()
        && trigger != Trigger::LinuxDrain
        && store::has_other_linux_queued_starts(id).await?
        // A copy a cut-off start already made holds its slot: the clone below replays it instead of queueing.
        && !matches!(reserved, Reserved::Existing { holds_slot: true })
    {
        let message = binding
            .waiting
            .as_ref()
            .filter(|wait| wait.code == INSTANCE_TASK_CAPACITY_REACHED)
            .map_or_else(
                || {
                    "Linux task starts are already waiting for capacity; this start joined the queue."
                        .to_owned()
                },
                |wait| wait.message.clone(),
            );
        fenced(id, &attempt, async {
            store::wait_linux_capacity(id, INSTANCE_TASK_CAPACITY_REACHED, &message, Utc::now())
                .await?;
            if reserved == Reserved::Unmaterialized {
                store::return_to_queue(id).await?;
            }
            tasks::publish(tasks::UPDATED, id).await
        })
        .await?;
        queue::wake_linux(host).await;
        return Ok(Provisioned::Waiting(WaitingView {
            code: INSTANCE_TASK_CAPACITY_REACHED,
            message,
        }));
    }
    let linux_epoch = if runner.is_none() {
        Some(queue::linux_epoch().await)
    } else {
        None
    };
    // A read-only placement refusal goes through the same wait and failover paths as
    // a refusal in the clone transaction. Core still makes the final capacity decision.
    let mut placement_error = if runner.is_none() && task.mode.is_manual() && task.owner.is_none() {
        host.check_linux_task_placement(project, &name, elsewhere.as_ref().map(|e| e.node.as_str()))
            .await
            .err()
    } else {
        None
    };
    if placement_error.is_none()
        && let Some(wait) = owner_thread::ensure_owner(host, &task, &attempt).await?
    {
        return Ok(wait);
    }
    let mut refused = Vec::new();
    let instance = loop {
        still_owns(id, &attempt).await?;
        let cloned = if let Some(error) = placement_error.take() {
            Err(error)
        } else {
            host.instance_clone(RestrictedClone {
                project,
                name: name.clone(),
                files: receipt_files(),
                runner: placement.clone(),
                preview: target.previews(),
                elsewhere: elsewhere.clone(),
            })
            .await
        };
        let finished = match cloned {
            Ok(cloned) => {
                fenced(id, &attempt, async {
                    if store::clear_wait(id).await? {
                        tasks::publish(tasks::UPDATED, id).await?;
                    }
                    Ok(())
                })
                .await?;
                admitted.signal();
                let (instance, operation) = cloned;
                let finished = finish(&**host, operation).await?;
                if finished.status == OperationStatus::Succeeded {
                    break instance;
                }
                Some(finished)
            }
            Err(refusal) if refusal.code == SEED_IN_FLIGHT => {
                fenced(id, &attempt, async {
                    store::wait(id, SEED_IN_FLIGHT, &refusal.message, Utc::now()).await?;
                    tasks::publish(tasks::UPDATED, id).await
                })
                .await?;
                return Ok(Provisioned::Waiting(WaitingView {
                    code: SEED_IN_FLIGHT,
                    message: refusal.message,
                }));
            }
            Err(refusal) if runner.is_none() && refusal.code == INSTANCE_TASK_CAPACITY_REACHED => {
                fenced(id, &attempt, async {
                    store::wait_linux_capacity(
                        id,
                        INSTANCE_TASK_CAPACITY_REACHED,
                        &refusal.message,
                        Utc::now(),
                    )
                    .await?;
                    if reserved == Reserved::Unmaterialized {
                        store::return_to_queue(id).await?;
                    }
                    tasks::publish(tasks::UPDATED, id).await
                })
                .await?;
                if should_rewake_linux_capacity(trigger, linux_epoch, queue::linux_epoch().await) {
                    queue::wake_linux(host).await;
                }
                return Ok(Provisioned::Waiting(WaitingView {
                    code: INSTANCE_TASK_CAPACITY_REACHED,
                    message: refusal.message,
                }));
            }
            Err(refusal) if placement.is_some() && local_capacity(refusal.code) => None,
            Err(refusal) if elsewhere.is_some() && refusal.code != ATTEMPT_SUPERSEDED => {
                return Ok(Provisioned::Stopped(stopped(
                    failover::get(id).await?.as_ref(),
                    &format!(
                        "No other Linux task node took its start: {}",
                        refusal.message
                    ),
                )));
            }
            Err(refusal) => {
                if placement.is_some()
                    && release_refused(&**host, id, project, &name, Some(&attempt)).await?
                {
                    // This attempt gave the reservation back itself: its failure still ends the request.
                    *owner = Owner::Released;
                    // The reservation held the slot: the Mac FIFO can use it now.
                    queue::wake(host).await;
                } else if refusal.code == "instance.placement_conflict"
                    && let Some(mac) = &placement
                {
                    // A failed copy can pin its name to a different Mac. Core made
                    // no VM here. Keep the name, and never free the original VM's slot.
                    let released = fenced(id, &attempt, async {
                        if host
                            .instance_named(project, &name)
                            .await?
                            .is_some_and(|copy| {
                                copy.restricted && copy.status == "failed" && copy.node != mac.node
                            })
                        {
                            return Ok(store::drop_slot(id).await?);
                        }
                        Ok(false)
                    })
                    .await?;
                    if released {
                        queue::wake(host).await;
                    }
                }
                return Err(refusal);
            }
        };
        if let (Some(mac), Some(runner)) = (&mut placement, runner)
            && finished
                .as_ref()
                .is_none_or(|op| op.error_code.as_deref().is_some_and(local_capacity))
        {
            refused.push(mac.node.clone());
            match clone_failed(host, id, &attempt, runner, &refused).await? {
                Spillover::Retry(node) => {
                    mac.node = node;
                    continue;
                }
                Spillover::Waiting(waiting) => {
                    // A release during spillover may have drained while we still held a slot.
                    if queue::mac_epoch().await != mac_epoch {
                        queue::redrain(host).await;
                    }
                    return Ok(Provisioned::Waiting(waiting));
                }
            }
        }
        let Some(finished) = finished else {
            return Err(superseded());
        };
        if finished.error_code.as_deref() == Some(INSTANCE_ROLLBACK_DESTROY_FAILED) {
            return Err(Refusal::conflict(
                INSTANCE_ROLLBACK_DESTROY_FAILED,
                finished
                    .error
                    .unwrap_or_else(|| format!("{} failed.", finished.kind)),
            ));
        }
        if placement.is_some() {
            fenced(id, &attempt, async { Ok(store::drop_slot(id).await?) }).await?;
            queue::wake(host).await;
        } else if let Some(outcome) = fail_over(
            host,
            FailedStart {
                id,
                project,
                name: &name,
                attempt: &attempt,
            },
            Seen::Failed(&finished),
        )
        .await?
        {
            return Ok(outcome);
        }
        return Err(failed(finished));
    };
    ready(
        host,
        id,
        ActiveCopy {
            instance,
            runner: placement.as_ref(),
        },
        attempt,
        owner,
    )
    .await
}

/// The one other copy of a start that failed on `node`. Core admits it only while `attempt` still owns the start and has
/// it to spend, in the same transaction.
fn elsewhere(id: i64, node: String, attempt: &store::Attempt) -> Elsewhere {
    let attempt = attempt.clone();
    Elsewhere {
        node,
        admitted: Arc::new(move || {
            let attempt = attempt.clone();
            Box::pin(async move {
                if !store::fence(id, &attempt).await? {
                    return Err(superseded());
                }
                failover::claim(id).await
            })
        }),
    }
}

/// A Linux start whose copy may have failed, and the attempt that owns it.
#[derive(Clone, Copy)]
struct FailedStart<'a> {
    id: i64,
    project: i64,
    name: &'a str,
    attempt: &'a store::Attempt,
}

/// How an attempt met the failed copy.
#[derive(Clone, Copy)]
enum Seen<'a> {
    /// Under the reserved name, before it asked core for a copy.
    Found {
        requested_at: Option<chrono::DateTime<Utc>>,
    },
    /// As the end of its own clone.
    Failed(&'a OperationFacts),
}

/// Moves a Linux start off the node its copy failed on, once per start request ([`failover`]). Only a failure core
/// confirms as the node's moves it, and only while another healthy eligible node exists. Core removes the failed copy
/// first; then the start waits in the Linux FIFO queue like any other, with that node excluded, so no second path places
/// a copy. `None` when the start goes on as usual: no copy failed, or its failure is no proof against the node.
async fn fail_over(
    host: &Arc<dyn Host>,
    failed: FailedStart<'_>,
    seen: Seen<'_>,
) -> HostResult<Option<Provisioned>> {
    let FailedStart {
        id,
        project,
        name,
        attempt,
    } = failed;
    let moved = failover::get(id).await?;
    let copy = host.instance_named(project, name).await?;
    let copy = match (&moved, copy) {
        // The start's other copy: whatever failed it, the start takes no third.
        (Some(first), Some(copy)) if first.rolled_back => {
            if copy.status != "failed" {
                return Ok(None);
            }
            let error = match seen {
                Seen::Failed(operation) => operation.error.as_deref(),
                Seen::Found { .. } => None,
            };
            let reason = format!(
                "Its one other copy, on node {}, failed too: {}",
                copy.node,
                error.unwrap_or("see its instance.create Operation.")
            );
            return Ok(Some(Provisioned::Stopped(stopped(moved.as_ref(), &reason))));
        }
        // Core admitted the other copy, and it is gone: the start had its attempt.
        (Some(first), None) if first.claimed => {
            return Ok(Some(Provisioned::Stopped(stopped(
                moved.as_ref(),
                "Its one other copy was removed before the task ran on it.",
            ))));
        }
        // Core removed the failed copy, but a restart came before the start was queued again.
        (Some(first), None) if !first.rolled_back => {
            return queue_elsewhere(host, failed, first).await.map(Some);
        }
        (_, None) => return Ok(None),
        (_, Some(copy)) => copy,
    };
    let Some(failure) = host.create_failure(copy.id).await? else {
        return Ok(None);
    };
    if let Seen::Found { requested_at } = seen
        && moved.is_none()
        && requested_at.is_none_or(|requested| failure.started_at < requested)
    {
        return Ok(None);
    }
    let first = fenced(id, attempt, failover::record(id, &failure)).await?;
    // Only a node that is ready now lets the failed copy go. A full one is: the queue waits for its slot.
    if !host.other_linux_task_node(project, &failure.node).await? {
        return Ok(Some(Provisioned::Stopped(stopped(
            Some(&first),
            "No other healthy Linux task node can take its start, so the failed copy stays.",
        ))));
    }
    still_owns(id, attempt).await?;
    let removed = queue::removing(host, id, remove_failed(&**host, project, name, copy.id)).await;
    if let Err(error) = removed {
        return Ok(Some(Provisioned::Stopped(stopped(
            Some(&first),
            &format!(
                "Orbit could not confirm that the failed copy is gone, so the start did not move: {}",
                error.message
            ),
        ))));
    }
    queue_elsewhere(host, failed, &first).await.map(Some)
}

/// Removes failed copy `copy` through core, which answers only once its node confirmed the container is gone. Then no
/// Instance may hold the start's reserved name.
async fn remove_failed(host: &dyn Host, project: i64, name: &str, copy: i64) -> HostResult<()> {
    if let Some(operation) = host.instance_destroy(copy).await? {
        wait(host, operation).await?;
    }
    if host.instance_named(project, name).await?.is_some() {
        return Err(reserved_mismatch(name));
    }
    Ok(())
}

/// Queues the start again behind the Linux starts that already wait, once its failed copy is gone. Its request and
/// reserved name stay; the reservation itself goes back, as for any start that waits for capacity.
async fn queue_elsewhere(
    host: &Arc<dyn Host>,
    failed: FailedStart<'_>,
    first: &failover::Failover,
) -> HostResult<Provisioned> {
    let id = failed.id;
    let message = format!(
        "{} The start waits for another Linux task node.",
        first.evidence()
    );
    fenced(id, failed.attempt, async {
        failover::rolled_back(id).await?;
        store::wait_linux_capacity(id, INSTANCE_TASK_CAPACITY_REACHED, &message, Utc::now())
            .await?;
        store::return_to_queue(id).await?;
        tasks::publish(tasks::UPDATED, id).await
    })
    .await?;
    tracing::warn!(
        task = id,
        node = first.node,
        cause = first.cause,
        operation = first.operation,
        "A task start leaves the node its copy failed on"
    );
    queue::wake_linux(host).await;
    Ok(Provisioned::Waiting(WaitingView {
        code: INSTANCE_TASK_CAPACITY_REACHED,
        message,
    }))
}

/// The refusal of a start that cannot move off its failed node, with the first failure and why it stops.
fn stopped(first: Option<&failover::Failover>, reason: &str) -> Refusal {
    let evidence = first.map_or_default(failover::Failover::evidence);
    let reason = reason.trim_end().trim_end_matches('.');
    let message = format!("{evidence} {reason}. Use task:start to try again.");
    Refusal::conflict(INSTANCE_FAILED, message.trim_start())
}

/// A task's active, unbound copy and the macOS runner its start asked for, if any.
#[derive(Debug, Clone, Copy)]
struct ActiveCopy<'a> {
    instance: i64,
    runner: Option<&'a MacRunner>,
}

/// Rechecks the base of the task's active copy ([`recheck`]) and binds it ([`bind_base`]), while `attempt` still owns the
/// start. A fresh clone, a recovered Linux copy and a replayed clone all end here.
async fn ready(
    host: &Arc<dyn Host>,
    id: i64,
    copy: ActiveCopy<'_>,
    attempt: store::Attempt,
    owner: &mut Owner,
) -> HostResult<Provisioned> {
    let base = recheck(host, id, copy, &attempt, owner).await?;
    if let Some(outcome) = check_blockers(host, id, copy, &base, &attempt, owner).await? {
        return Ok(outcome);
    }
    match bind_base(id, copy.instance, &attempt, &base).await {
        Ok(()) => {}
        // A blocker added while the copy was made: the copy goes and the start waits for it.
        Err(refusal) if refusal.code == dependencies::BLOCKED => {
            return match check_blockers(host, id, copy, &base, &attempt, owner).await? {
                Some(outcome) => Ok(outcome),
                None => Err(refusal),
            };
        }
        // A manual task whose owner was unbound while the copy was made: remove the copy and release its slot.
        Err(refusal) if refusal.code == owner_thread::OWNER_REQUIRED => {
            if refuse_base(host, id, copy.instance, copy.runner, &attempt, &refusal).await? {
                *owner = Owner::Released;
            }
            return Err(refusal);
        }
        Err(refusal) => return Err(refusal),
    }
    crate::relay::changed(&**host).await;
    Ok(Provisioned::Instance(copy.instance, attempt))
}

/// Right before binding the task's active copy: its blockers must still all be complete, and its starting commit
/// (`base`) must contain the merge of each same-Project blocker ([`dependencies::base_contains`]). A copy that started
/// too early is removed and the start waits for a newer seed ([`dependencies::BASE_BEHIND`]); a blocker added meanwhile
/// removes it and the start waits for that blocker. A merge that cannot be checked removes the copy, gives its
/// reservation back and flags the task, as a refused base does ([`refuse_base`]). `None` when the start may bind.
async fn check_blockers(
    host: &Arc<dyn Host>,
    id: i64,
    copy: ActiveCopy<'_>,
    base: &ActualBase,
    attempt: &store::Attempt,
    owner: &mut Owner,
) -> HostResult<Option<Provisioned>> {
    let task = group(id).await?;
    let unknown = match dependencies::gate(id, task.project_id).await? {
        dependencies::Gate::Waiting { ids, ended, wait } => {
            let reason = "Another task must complete first, so Orbit removed it.";
            let outcome = park_copy(host, id, copy, attempt, reason, async {
                let task = group(id).await?;
                let (message, freed) =
                    dependencies::hold(&task, &ids, ended.as_deref(), wait).await?;
                Ok((dependencies::BLOCKED, message, freed))
            })
            .await?;
            return Ok(Some(outcome));
        }
        dependencies::Gate::Unverifiable(message) => message,
        dependencies::Gate::Clear => {
            match dependencies::base_contains(&**host, id, task.project_id, base.commit.as_deref())
                .await?
            {
                dependencies::Base::Contains => return Ok(None),
                dependencies::Base::Behind(ids) => {
                    let commit = base.commit.as_deref().unwrap_or("?");
                    let message = dependencies::behind_message(&ids, commit);
                    let reason = format!(
                        "It started from {commit}, which does not contain the merge of a task this one waited for, so Orbit removed it."
                    );
                    let outcome = park_copy(host, id, copy, attempt, &reason, async {
                        let freed =
                            store::park_start(id, dependencies::BASE_BEHIND, &message, Utc::now())
                                .await?;
                        tasks::publish(tasks::UPDATED, id).await?;
                        Ok((dependencies::BASE_BEHIND, message.clone(), freed))
                    })
                    .await?;
                    return Ok(Some(outcome));
                }
                dependencies::Base::Unknown(message) => message,
            }
        }
    };
    let refusal = dependencies::unverified(unknown);
    if refuse_base(host, id, copy.instance, copy.runner, attempt, &refusal).await? {
        *owner = Owner::Released;
    }
    Err(refusal)
}

/// Removes the task's unbound copy and, while `attempt` still owns the start, parks the start with `park` in the same
/// transaction as the fence: its request and reserved name stay, so the next signal clones again. The slot or Linux
/// capacity the copy held goes back to its queue. A copy core cannot remove fails the attempt. A start that already took
/// its one other copy ([`failover`]) cannot clone again: it stops with `reason` instead of waiting.
async fn park_copy(
    host: &Arc<dyn Host>,
    id: i64,
    copy: ActiveCopy<'_>,
    attempt: &store::Attempt,
    reason: &str,
    park: impl Future<Output = HostResult<(&'static str, String, Option<String>)>> + Send,
) -> HostResult<Provisioned> {
    still_owns(id, attempt).await?;
    if let Some(operation) = host.instance_destroy(copy.instance).await? {
        wait(&**host, operation).await?;
    }
    if let Some(first) = failover::get(id).await?.filter(|first| first.claimed) {
        queue::wake_linux(host).await;
        let reason = format!("Its one other copy cannot run the task. {reason}");
        return Ok(Provisioned::Stopped(stopped(Some(&first), &reason)));
    }
    let (code, message, freed) = fenced(id, attempt, park).await?;
    match (copy.runner, freed) {
        (_, Some(_)) | (Some(_), None) => queue::wake(host).await,
        (None, None) => queue::wake_linux(host).await,
    }
    Ok(Provisioned::Waiting(WaitingView { code, message }))
}

/// A task's copy that cannot run the task's first turn: a Linux copy of a previewed draft whose starting commit is
/// unknown, or a macOS VM on another node or template than the task's runner. The start removes the copy, gives its
/// reservation and any VM slot back, and flags the task.
pub(crate) const BASE_INCOMPATIBLE: &str = "tasks.base_incompatible";

/// What the task's copy actually started from, recorded when it is bound, and the note the first turn carries when it
/// is not the base its draft was previewed against.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ActualBase {
    pub commit: Option<String>,
    pub vm_template: Option<String>,
    pub note: Option<String>,
}

/// A full 40-character commit SHA, lower-cased.
fn full_commit(text: &str) -> Option<String> {
    (text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| text.to_ascii_lowercase())
}

/// The base recheck's decision for copy `copy` of a task with macOS runner `runner`, if any, whose draft was
/// previewed against `previewed`, in a Project whose default branch is `default_branch`. `recorded` is the commit an
/// earlier attempt already recorded for this reservation.
///
/// - A macOS VM must run on the runner's node from the runner's template, whatever the draft says.
/// - A Linux copy of a draft with a previewed commit must report the commit it started from.
/// - A copy that started elsewhere than the previewed base still runs: its first turn says so. `base_ref` is compared
///   with the Project's default branch, which the copy's seed follows, never with the copy's own task branch.
/// - A task without provenance records what its copy reported, and is never refused for a missing commit.
fn assess(
    runner: Option<&MacRunner>,
    previewed: Option<&crate::brief::draft::PreviewedBase>,
    default_branch: Option<&str>,
    copy: &orbit_extension::InstanceFacts,
    recorded: Option<&str>,
) -> Result<ActualBase, Refusal> {
    let vm_template = match runner {
        Some(runner) => {
            if copy.node != runner.node
                || copy.vm_template.as_deref() != Some(runner.vm_template.name.as_str())
            {
                return Err(Refusal::conflict(
                    BASE_INCOMPATIBLE,
                    format!(
                        "The task's VM runs template {} on node {}, not the task runner's template {} on node {}; the start removed it and ran no turn.",
                        copy.vm_template.as_deref().unwrap_or("(unknown)"),
                        copy.node,
                        runner.vm_template.name,
                        runner.node,
                    ),
                ));
            }
            Some(runner.vm_template.name.clone())
        }
        None => None,
    };
    let commit = copy
        .starting_commit
        .as_deref()
        .and_then(full_commit)
        .or_else(|| recorded.and_then(full_commit));
    let previewed_commit = previewed.and_then(|base| base.base_commit.as_deref());
    if runner.is_none()
        && let Some(previewed_commit) = previewed_commit
        && commit.is_none()
    {
        return Err(Refusal::conflict(
            BASE_INCOMPATIBLE,
            format!(
                "The task's draft was previewed against commit {previewed_commit}, but its copy reported no starting commit to recheck it against; the start removed the copy and ran no turn."
            ),
        ));
    }
    let note = match (previewed, commit.as_deref()) {
        (Some(previewed), Some(actual)) => drift_note(previewed, default_branch, actual),
        _ => None,
    };
    Ok(ActualBase {
        commit,
        vm_template,
        note,
    })
}

/// The first turn's note when the copy started from another ref or commit than the draft was previewed against.
fn drift_note(
    previewed: &crate::brief::draft::PreviewedBase,
    default_branch: Option<&str>,
    actual: &str,
) -> Option<String> {
    let previewed_commit = previewed.base_commit.as_deref()?;
    let previewed_ref = previewed.base_ref.as_deref().unwrap_or("(no ref)");
    let ref_moved =
        default_branch.is_some_and(|branch| Some(branch) != previewed.base_ref.as_deref());
    if !ref_moved && previewed_commit.eq_ignore_ascii_case(actual) {
        return None;
    }
    let actual_ref = default_branch.unwrap_or("the Project's default branch");
    Some(format!(
        "Base drift: this brief was previewed against {previewed_ref} at {previewed_commit}, but the task checkout started from {actual_ref} at {actual}. Check that the brief still applies to the code you find before you change it."
    ))
}

/// Rechecks the task's active, unbound copy before its first turn ([`assess`]), from the draft's saved provenance, the
/// Project's default branch and the copy's own facts. A copy that cannot run the turn is removed, its reservation and
/// any VM slot are given back and the task is flagged ([`refuse_base`]): the attempt then no longer owns a reservation.
async fn recheck(
    host: &Arc<dyn Host>,
    id: i64,
    copy: ActiveCopy<'_>,
    attempt: &store::Attempt,
    owner: &mut Owner,
) -> HostResult<ActualBase> {
    let facts = host.instance(copy.instance).await?.ok_or_else(|| {
        Refusal::conflict(
            "tasks.instance_unavailable",
            "The task's copy is gone before its first turn.",
        )
    })?;
    let previewed = crate::brief::draft::previewed_base(id).await?;
    let default_branch = match &previewed {
        Some(base) if base.base_ref.is_some() => host
            .project_by_id(facts.project_id)
            .await?
            .and_then(|project| project.default_branch),
        _ => None,
    };
    let (recorded, _) = store::actual_base(id).await?;
    match assess(
        copy.runner,
        previewed.as_ref(),
        default_branch.as_deref(),
        &facts,
        recorded.as_deref(),
    ) {
        Ok(base) => Ok(base),
        Err(refusal) => {
            if refuse_base(host, id, facts.id, copy.runner, attempt, &refusal).await? {
                *owner = Owner::Released;
            }
            Err(refusal)
        }
    }
}

/// Flags the task with the base recheck's `refusal`, removes its copy, and gives its reservation, with any VM slot it
/// holds, back, so nothing leaks: the Mac FIFO, or the Linux queue, may use the slot at once. Only `attempt`, while
/// it still owns the start, does any of it. A copy core could not remove keeps the reservation, so a later start finds
/// it again and a cancel removes it. Answers whether the reservation was given back.
async fn refuse_base(
    host: &Arc<dyn Host>,
    id: i64,
    copy: i64,
    runner: Option<&MacRunner>,
    attempt: &store::Attempt,
    refusal: &Refusal,
) -> HostResult<bool> {
    fenced(id, attempt, async {
        if store::flag(
            id,
            AttentionReason::StartFailed,
            Some(&refusal.message),
            Utc::now(),
        )
        .await?
        {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await?;
    let removed = match host.instance_destroy(copy).await {
        Ok(Some(operation)) => wait(&**host, operation).await,
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    };
    if let Err(error) = removed {
        tracing::warn!(
            task = id,
            instance = copy,
            code = error.code,
            "Could not remove a task copy the base recheck refused"
        );
        return Ok(false);
    }
    fenced(id, attempt, async {
        if store::release_reservation(id).await? {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    })
    .await?;
    match runner {
        Some(_) => queue::wake(host).await,
        None => queue::wake_linux(host).await,
    }
    Ok(true)
}

/// A reserved copy that is not the restricted copy this task's start makes under the name: another Project's kind, an
/// unrestricted or production Instance, another node, branch, preview or platform. The start keeps its reservation and
/// clones nothing; an operator resolves it.
pub(crate) const RESERVED_MISMATCH: &str = "tasks.reserved_instance_mismatch";

/// A reserved copy being destroyed, or in a state the start cannot read: the start clones nothing now and a resumed
/// start retries later, once the name is free or the copy settled.
pub(crate) const RESERVED_UNAVAILABLE: &str = "tasks.reserved_instance_unavailable";

/// What a start found under its unbound reserved name before admitting a fresh copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reserved {
    /// No VM occupies the claim, including after a completed capacity refusal.
    Unmaterialized,
    /// The authenticated, matching active Linux copy an interrupted attempt made: the start binds it with no clone.
    Active(i64),
    /// A matching copy whose create is running or failed, or a macOS VM: the clone replays its existing `instance.create`
    /// or redoes it in place, so core's runner and template identity checks run. `holds_slot` while it runs awake.
    Existing { holds_slot: bool },
}

/// Probes the unbound reserved name with the identity checks a task instance read uses ([`wake::copy_of`]). A failed
/// lookup fails the attempt: it never counts as proof that no copy exists. Only a Linux copy is recovered without core's
/// clone: its node must be a Linux node and its branch and preview domain the ones its clone asked for. A macOS VM's
/// template is checked only by core, so its copy goes through the clone's replay.
async fn probe(
    host: &dyn Host,
    task: &Row,
    binding: &store::TaskInstance,
    target: &Target,
) -> HostResult<Reserved> {
    let Some(copy) = host.instance_named(task.project_id, &binding.name).await? else {
        return Ok(Reserved::Unmaterialized);
    };
    let runner = target.runner();
    // A capacity refusal leaves a failed record under the reserved name, even
    // across a spillover or a Project template change. Core rechecks this evidence
    // before replacing it. Other failures retain the template identity check.
    let mut identity = binding.clone();
    let refused = copy.status == "failed"
        && runner.is_some()
        && copy.vm_template.is_some()
        && host.vm_create_refused(copy.id).await?;
    if refused
        || (copy.status == "failed"
            && runner.is_some_and(|r| copy.vm_template.as_ref() == Some(&r.vm_template)))
    {
        identity.host = None;
    }
    if !wake::copy_of(task, &identity, &copy)
        || (runner.is_some()
            && copy.status != "failed"
            && binding.host.as_ref() != Some(&copy.node))
    {
        return Err(reserved_mismatch(&binding.name));
    }
    let awake = copy.power == "awake";
    match copy.status.as_str() {
        "active" if runner.is_none() => {
            if linux_copy(host, binding, target, &copy).await? {
                Ok(Reserved::Active(copy.id))
            } else {
                Err(reserved_mismatch(&binding.name))
            }
        }
        "active" | "creating" => Ok(Reserved::Existing { holds_slot: awake }),
        "failed" if refused => Ok(Reserved::Unmaterialized),
        "failed" => Ok(Reserved::Existing { holds_slot: false }),
        "destroying" => Err(Refusal::new(
            503,
            RESERVED_UNAVAILABLE,
            format!(
                "The task's reserved Instance [{}] is being removed; the start clones nothing until it is gone.",
                binding.name
            ),
        )),
        _ => Err(Refusal::new(
            503,
            RESERVED_UNAVAILABLE,
            format!(
                "The task's reserved Instance [{}] is {}; the start clones nothing until it settles.",
                binding.name, copy.status
            ),
        )),
    }
}

/// Whether active copy `copy` is the restricted Linux copy a clone for `target` made under `binding`'s name: on a Linux
/// node, on its own branch, with the private preview domain the clone asked for, if any. A failed node lookup fails.
async fn linux_copy(
    host: &dyn Host,
    binding: &store::TaskInstance,
    target: &Target,
    copy: &orbit_extension::InstanceFacts,
) -> HostResult<bool> {
    let domain = target
        .previews()
        .then(|| format!("{}.{}", binding.name, host.domain_suffix()));
    if copy.branch.as_deref() != Some(binding.name.as_str()) || copy.domain != domain {
        return Ok(false);
    }
    Ok(host
        .node(&copy.node)
        .await?
        .is_some_and(|node| node.platform == "linux"))
}

fn reserved_mismatch(name: &str) -> Refusal {
    Refusal::conflict(
        RESERVED_MISMATCH,
        format!(
            "Instance [{name}] is not the restricted copy this task's start makes under its reserved name; the start clones nothing."
        ),
    )
}

/// Binds the ready copy to the task and saves the implementer's first turn, pending, in one transaction: a restart
/// after it commits resends that turn, and one before it leaves the start requested, so it runs again. The same
/// transaction records what the copy actually started from and puts the base recheck's drift note, if any, into the
/// first turn ([`recheck`]).
///
/// This is the durable dispatch boundary: inside the same transaction it checks again that the task is still `todo`
/// and meets the complete todo contract ([`check_start`]).
/// Only `attempt`, while it still owns the task's start, binds: a stale one fails with [`ATTEMPT_SUPERSEDED`] and
/// binds, flags and queues nothing.
pub(crate) fn require_owner(task: &Row) -> HostResult<()> {
    owner_thread::require_owner(task)
}

pub(crate) async fn bind_base(
    id: i64,
    instance: i64,
    attempt: &store::Attempt,
    base: &ActualBase,
) -> HostResult<()> {
    fenced(id, attempt, async {
        let task = tasks::find(id).await?;
        check_start(&task, None).await?;
        // The last check before the first turn: every blocker is still complete.
        if !dependencies::gate(id, task.project_id).await?.clear() {
            return Err(dependencies::blocked());
        }
        owner_thread::require_owner(&task)?;
        store::provisioned(id, instance, Utc::now()).await?;
        store::record_actual_base(id, base.commit.as_deref(), base.vm_template.as_deref()).await?;
        clear_start_failed(id).await?;
        crate::retries::done(id, crate::retries::RetryKind::Start).await?;
        workflow::queue_first_turn(id, base.note.as_deref()).await?;
        workflow::changed(id).await
    })
    .await
}

/// Binds new task `id` to `prepared`, an Instance that already holds the work it goes on with, and saves its first turn,
/// pending, in the caller's transaction. No provisioning attempt ever runs for the task, so nothing clones over the
/// checkout, resets it or removes it as a refused base. The first turn goes out once the transaction commits; a restart
/// resends it ([`workflow::reconcile`]), and its failure flags the task and retries as any turn's does.
///
/// The Instance must be the copy a start of the task would have made and be ready for a turn now: that start's own
/// identity checks ([`wake::copy_of`], [`linux_copy`]), the base commit the caller names, and no other task.
pub(crate) async fn bind_prepared(id: i64, prepared: &PreparedInstance) -> HostResult<()> {
    let host: Arc<dyn Host> = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?
        .into();
    let unavailable = || {
        Refusal::conflict(
            "tasks.instance_unavailable",
            "The task needs an active restricted Linux Instance on its own branch that no other task has.",
        )
    };
    let copy = host
        .instance(prepared.instance)
        .await?
        .ok_or_else(unavailable)?;
    if copy.name != prepared.name
        || copy.status != "active"
        || copy.power != "awake"
        || copy.vm_template.is_some()
        || copy.starting_commit.as_ref() != Some(&prepared.base_commit)
        || crate::scheduled::names_instance(&prepared.name, prepared.instance).await?
    {
        return Err(unavailable());
    }
    store::reserve_instance(id, &prepared.name).await?;
    let task = group(id).await?;
    let binding = store::task_instance(id).await?.ok_or_else(superseded)?;
    let target = Target::Linux { preview: false };
    if !wake::copy_of(&task, &binding, &copy)
        || !linux_copy(&*host, &binding, &target, &copy).await?
    {
        return Err(unavailable());
    }
    owner_thread::require_owner(&task)?;
    store::provisioned(id, prepared.instance, Utc::now()).await?;
    store::record_actual_base(id, Some(&prepared.base_commit), None).await?;
    workflow::queue_first_turn(id, None).await?;
    laravel::db::after_commit(move || async move {
        spawn_counted(async move {
            if let Err(error) = Box::pin(first_prepared_turn(&host, id)).await {
                tracing::warn!(
                    task = id,
                    code = error.code,
                    "The first turn in a prepared Instance did not go out"
                );
            }
        })
        .await;
        Ok(())
    })
    .await
    .map_err(crate::database_error)
}

/// Sends the first turn [`bind_prepared`] saved, unless a cancel ended the task meanwhile.
async fn first_prepared_turn(host: &Arc<dyn Host>, id: i64) -> HostResult<()> {
    let _lock = host.lock(SLUG, &id.to_string()).await?;
    if !store::get(id).await?.is_some_and(|task| {
        tasks::status_of(&task).is_ok_and(TaskStatus::active) && task.hold().is_none()
    }) {
        return Ok(());
    }
    // The nodes relay Conn only for the Instances of tasks, and this one just became one.
    crate::relay::changed(&**host).await;
    let sent = workflow::resume(host, id).await;
    if let Err(error) = &sent {
        // A turn Conn or the credential check refused is flagged already, with its retry.
        let flagged = store::get(id)
            .await?
            .is_none_or(|task| task.hold().is_some());
        if !flagged {
            crate::flag_turn_failed(id, &error.message, &TurnFailure::dispatch(error)).await?;
        }
    }
    sent
}

/// [`bind_base`] with no recorded base, for a test.
#[cfg(test)]
pub(crate) async fn bind(id: i64, instance: i64, attempt: &store::Attempt) -> HostResult<()> {
    bind_base(id, instance, attempt, &ActualBase::default()).await
}

/// Claims the task's reservation for a new attempt, for a test.
#[cfg(test)]
pub(crate) async fn claim_for_test(id: i64) -> store::Attempt {
    tasks::transaction(async { Ok(store::claim_attempt(id).await?) })
        .await
        .unwrap()
        .expect("a reserved task Instance")
}

/// [`bind`] for a test, as a newly claimed attempt that owns the task's start.
#[cfg(test)]
pub(crate) async fn bind_claimed(id: i64, instance: i64) -> HostResult<()> {
    let attempt = claim_for_test(id).await;
    bind(id, instance, &attempt).await
}

/// The message of a task [`flag_stranded`] flags.
pub(crate) const STRANDED: &str =
    "The Hub stopped before it queued the implementer's first turn. Use task:start to queue it.";

/// Flags each `running` task that has its Instance but no workflow `turn_failed`, so `task:start` queues its first turn.
/// Only a start a restart cut off between binding the Instance and saving the first turn, before both shared one
/// transaction ([`bind_base`]), leaves one. A task another step holds is skipped: that step owns it.
pub(crate) async fn flag_stranded(host: &dyn Host) -> HostResult<()> {
    for id in store::stranded().await? {
        let _lock = match host.try_lock(SLUG, &id.to_string()) {
            Ok(lock) => lock,
            Err(error) if error.code == "extension.busy" => continue,
            Err(error) => return Err(error),
        };
        if store::stranded().await?.contains(&id) {
            tracing::warn!(task = id, "Flagging a running task that has no workflow");
            let failure = TurnFailure::only(TurnFailureReason::DispatchFailed);
            crate::flag_turn_failed(id, STRANDED, &failure).await?;
        }
    }
    Ok(())
}

/// The private preview of a manual Linux task's copy: only once the copy is active and its own private Route
/// under the configured suffix is live, bound to this task's Instance and the node core placed it on.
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
    let Some(domain) = preview_domain(host, task, binding) else {
        return Ok(None);
    };
    let Some(id) = binding.instance_id else {
        return Ok(None);
    };
    let facts = host.instance(id).await?;
    let route = host.route(&domain).await?;
    Ok(live_preview(
        task,
        binding,
        &domain,
        facts.as_ref(),
        route.as_ref(),
    ))
}

/// The private domain a manual task's copy would serve its preview at; none for a task that has no preview.
pub(crate) fn preview_domain(
    host: &dyn Host,
    task: &Row,
    binding: &store::TaskInstance,
) -> Option<String> {
    let open = tasks::status_of(task).is_ok_and(|status| !status.ended());
    (binding.instance_id.is_some() && task.mode.is_manual() && open)
        .then(|| format!("{}.{}", binding.name, host.domain_suffix()))
}

/// The preview at `domain`, only while the task's own active copy serves it through a live private Route.
pub(crate) fn live_preview(
    task: &Row,
    binding: &store::TaskInstance,
    domain: &str,
    facts: Option<&InstanceFacts>,
    route: Option<&RouteFacts>,
) -> Option<Preview> {
    let facts = facts.filter(|facts| {
        facts.project_id == task.project_id
            && facts.name == binding.name
            && facts.restricted
            && !facts.production
            && facts.status == "active"
            && facts.domain.as_deref() == Some(domain)
    })?;
    route.filter(|route| {
        route.instance_id == Some(facts.id)
            && route.node == facts.node
            && route.publication == "private"
            && route.status == "active"
    })?;
    Some(Preview {
        url: format!("https://{domain}"),
        node: facts.node.clone(),
    })
}

enum SlotAdmission {
    Admitted(String),
    Waiting(WaitingView),
    /// Return the refusal after committing the release of the unused reservation.
    Released(Refusal),
}

/// Recheck the runner in the slot transaction. A dependency or queue wait may have
/// outlived the node, and only a valid host can admit a VM or queue it for capacity.
async fn admit_slot(
    host: &dyn Host,
    task: &Row,
    binding: &store::TaskInstance,
    attempt: &store::Attempt,
    runner: &runner::Runner,
    reserved: Reserved,
) -> HostResult<(SlotAdmission, bool)> {
    let id = task.id;
    fenced(id, attempt, async {
        let nodes = match runner::admit(host, runner, task.project_id).await {
            Ok(nodes) => nodes,
            Err(refusal) if refusal.status < 500 || refusal.code == runner::NODE_UNAVAILABLE => {
                if host
                    .instance_named(task.project_id, &binding.name)
                    .await?
                    .is_some()
                {
                    return Err(refusal);
                }
                store::release_reservation(id).await?;
                tasks::publish(tasks::UPDATED, id).await?;
                return Ok((SlotAdmission::Released(refusal), false));
            }
            Err(error) => return Err(error),
        };
        let now = Utc::now();
        let freed = if reserved == Reserved::Unmaterialized
            && binding.slot_held
            && let Some(node) = &binding.host
        {
            store::revalidate_claim(id, node, runner, &nodes).await?
        } else {
            false
        };
        match store::admit(id, runner, &nodes, now).await? {
            Admission::Slot(node) => Ok((SlotAdmission::Admitted(node), freed)),
            Admission::Queued { position } => {
                let message = runner.queued_wait(&nodes, position);
                store::wait(id, INSTANCE_VM_LIMIT_REACHED, &message, now).await?;
                if reserved == Reserved::Unmaterialized {
                    store::return_to_queue(id).await?;
                }
                tasks::publish(tasks::UPDATED, id).await?;
                // Free compatible slots withheld for older waiters need a drain too.
                let drain = freed
                    || store::select_mac_task_placement(runner, &nodes, &[])
                        .await?
                        .is_some();
                Ok((
                    SlotAdmission::Waiting(WaitingView {
                        code: INSTANCE_VM_LIMIT_REACHED,
                        message,
                    }),
                    drain,
                ))
            }
        }
    })
    .await
}

fn local_capacity(code: &str) -> bool {
    matches!(
        code,
        INSTANCE_VM_LIMIT_REACHED | INSTANCE_VM_TEMPLATE_UNVERIFIED | "conn.port_unavailable"
    )
}

enum Spillover {
    Retry(String),
    Waiting(WaitingView),
}

/// A capacity refusal, or one of a template not verified for the approved provider CLIs, made no VM. Move the slot atomically, trying each Mac at most once
/// in this attempt. Only exhaustion restores the original FIFO position.
async fn clone_failed(
    host: &Arc<dyn Host>,
    id: i64,
    attempt: &store::Attempt,
    runner: &runner::Runner,
    refused: &[String],
) -> HostResult<Spillover> {
    fenced(id, attempt, async {
        let nodes = host.mac_task_nodes().await?;
        let now = Utc::now();
        if let Some(node) = store::spillover(id, runner, &nodes, refused, now).await? {
            return Ok(Spillover::Retry(node));
        }
        let message = format!("{}.", runner.waits_for(&nodes));
        store::requeue(id, INSTANCE_VM_LIMIT_REACHED, &message, now).await?;
        let task = group(id).await?;
        let binding = store::task_instance(id).await?.ok_or_else(superseded)?;
        if host
            .instance_named(task.project_id, &binding.name)
            .await?
            .is_none()
        {
            store::return_to_queue(id).await?;
        }
        tasks::publish(tasks::UPDATED, id).await?;
        Ok(Spillover::Waiting(WaitingView {
            code: INSTANCE_VM_LIMIT_REACHED,
            message,
        }))
    })
    .await
}

/// A macOS runner start that core refused at once (an unknown, offline or non-macOS node, an invalid
/// template) made no Instance, so its reserved name goes with the request and the task is configurable again. A name
/// whose Instance an earlier attempt made stays for the retry or the cancel. Answers whether no Instance exists. An
/// attempt's refusal releases the reservation only while `attempt` still owns it; a stale attempt fails with
/// [`ATTEMPT_SUPERSEDED`] and leaves the newer attempt's reservation as it is.
async fn release_refused(
    host: &dyn Host,
    id: i64,
    project: i64,
    name: &str,
    attempt: Option<&store::Attempt>,
) -> HostResult<bool> {
    if host.restricted_instance(project, name).await?.is_some() {
        return Ok(false);
    }
    let work = Box::pin(async {
        if store::release_reservation(id).await? {
            tasks::publish(tasks::UPDATED, id).await?;
        }
        Ok(())
    });
    match attempt {
        Some(attempt) => fenced(id, attempt, work).await?,
        None => tasks::transaction(work).await?,
    }
    Ok(true)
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
    /// How a pending teardown records the end.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Complete => "complete",
        }
    }

    pub(crate) fn parse(word: &str) -> Option<Self> {
        match word {
            "cancel" => Some(Self::Cancel),
            "complete" => Some(Self::Complete),
            _ => None,
        }
    }

    /// The Operation the end runs as: `tasks.cancel`, or `tasks.complete` ([`crate::merged::KIND`]) for every end of a
    /// merged task, whether `task:complete`, its merged webhook or its safety wake started it.
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Cancel => CANCEL,
            Self::Complete => crate::merged::KIND,
        }
    }

    /// Whether the task's state admits the end. `task:complete` also needs a confirmed merge
    /// ([`crate::merged::confirm`]), which this passive check does not ask GitHub for.
    pub(crate) fn check(self, task: &Row) -> HostResult<()> {
        match (self, tasks::status_of(task)?) {
            (Self::Cancel, TaskStatus::Completed) => Err(Refusal::conflict(
                "tasks.not_cancellable",
                "A completed task cannot be cancelled.",
            )),
            // A confirmed merge is the task's result: it ends only with `task:complete`, also while its cleanup failed.
            (Self::Cancel, _) if task.merged_at.is_some() => Err(Refusal::conflict(
                "tasks.not_cancellable",
                "The task's pull request merged. Use task:complete to end it and remove its Instance.",
            )),
            // A task whose pull request merged while it was still at work ends with `task:complete` too.
            (Self::Complete, status)
                if !matches!(status, TaskStatus::WaitingForReview | TaskStatus::Completed)
                    && (task.merged_at.is_none() || !status.active()) =>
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

/// `task:cancel` and `task:complete`. `task:complete` is admitted only on a confirmed merge, recorded or read live from
/// GitHub under the task lock ([`crate::merged::confirm`]); `task:cancel` is refused once the task merged. `input.force`
/// skips only the unsaved-work check before the task Instance is removed ([`teardown`]); it is recorded in the
/// Operation's input and its result warns of it. The caller's authorization, the merge and the task's own Instance are
/// checked as without it.
pub(crate) async fn end(
    host: Arc<dyn Host>,
    id: i64,
    end: End,
    input: teardown::EndInput,
) -> HostResult<axum::response::Response> {
    let lock = host.try_lock(SLUG, &id.to_string())?;
    let task = group(id).await?;
    end.check(&task)?;
    if matches!(end, End::Complete) {
        crate::merged::confirm(&host, &task).await?;
    }
    let recovery = crate::deliveries::recovering(id).await;
    if matches!(end, End::Complete) {
        crate::retries::clear(id).await?;
    }
    let worker = Arc::clone(&host);
    let result = host
        .start_operation_with_input(
            end.kind(),
            input.operation_input(id),
            lock,
            Box::pin(async move {
                let ended = run(&worker, id, end, input.check(), Asked::Request).await;
                drop(recovery);
                if let Err(error) = tasks::transaction(crate::deliveries::observe(id)).await {
                    tracing::warn!(
                        task = id,
                        code = error.code,
                        "Could not observe task after end"
                    );
                }
                ended?;
                if input.force {
                    tracing::warn!(task = id, "A forced end skipped the unsaved-work check");
                }
                crate::recovery::output(id, input.force.then_some(teardown::FORCED)).await
            }),
        )
        .await;
    if result.is_err()
        && let Err(error) = tasks::transaction(crate::deliveries::observe(id)).await
    {
        tracing::warn!(
            task = id,
            code = error.code,
            "Could not observe task after end refusal"
        );
    }
    result
}

/// The Operation of `task:cancel`, and of a cancel its safety wake resumes. Every end of a merged task runs as
/// `tasks.complete` ([`End::kind`]).
pub(crate) const CANCEL: &str = "tasks.cancel";

/// Who asked for an end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// An explicit request: a cancel starts a new attempt ([`store::open_cancel_attempt`]) and replaces the task's
    /// automatic retries, once GitHub answered.
    Request,
    /// The Hub itself: a merge, a closed pull request, or a safety wake that resumes an end.
    Hub,
    /// A node-return retry of a merged task whose automatic cleanup budget is already spent: runs once without
    /// creating a new retry row if removal fails again.
    ExhaustedCleanup,
}

/// Ends task `id` while the caller's Operation holds the task lock: `task:cancel`, `task:complete`, the end of a merged
/// pull request (`crate::merged`) and an end its safety wake resumes share it. Unless `check` skips it, the task Instance is
/// removed only once its unsaved work is known to be safe ([`teardown::guard`]): otherwise the end is held, or waits for
/// its one safety wake, and the task stays open with its Instance.
///
/// A cancel closes the pull request only after that, so one that is held leaves it open. Each step proves again what the
/// slow one before it could have made stale: the close reads the pull request live, and the work is read once more after
/// it, before the Instance goes. The caller's task lock keeps every other step of Orbit out meanwhile.
pub(crate) async fn close(
    worker: &Arc<dyn Host>,
    id: i64,
    end: End,
    check: teardown::Check,
) -> HostResult<()> {
    run(worker, id, end, check, Asked::Hub).await
}

/// One cleanup attempt for a merged task whose automatic cleanup budget already ran out, triggered when its hosting
/// node returned. Leaves `task_retries` empty if removal fails again.
pub(crate) async fn close_exhausted_cleanup(
    worker: &Arc<dyn Host>,
    id: i64,
    check: teardown::Check,
) -> HostResult<()> {
    run(worker, id, End::Complete, check, Asked::ExhaustedCleanup).await
}

/// [`close`], for whoever `asked`. A queued start of the task is passed over from here on, and looked at again if the
/// end is refused or fails ([`queue::removing`]).
async fn run(
    worker: &Arc<dyn Host>,
    id: i64,
    end: End,
    check: teardown::Check,
    asked: Asked,
) -> HostResult<()> {
    let end = Box::pin(end_held(worker, id, end, check, asked));
    queue::removing(worker, id, end).await
}

/// Resolve the same Instance for removal and for a retry when its node returns.
/// A Hub restart can interrupt a clone before its ID is recorded.
pub(crate) async fn cleanup_instance(
    host: &dyn Host,
    project: i64,
    binding: &store::TaskInstance,
) -> HostResult<Option<i64>> {
    match binding.instance_id {
        Some(id) => Ok(Some(id)),
        None => host.restricted_instance(project, &binding.name).await,
    }
}

/// [`run`], while the Linux start worker passes the task over.
async fn end_held(
    worker: &Arc<dyn Host>,
    id: i64,
    end: End,
    check: teardown::Check,
    asked: Asked,
) -> HostResult<()> {
    let task = group(id).await?;
    end.check(&task)?;
    let cancels = matches!(end, End::Cancel) && task.ended_at.is_none();
    if cancels {
        // Nothing of the task changes before GitHub answers: a merge wins, and an outage refuses.
        settle_pull_request(worker, &task, PullRequestStep::Read).await?;
    }
    if matches!(end, End::Cancel) && asked == Asked::Request {
        // Not before that answer: a cancel that an outage refused must leave the retries that would go on without it.
        tasks::transaction(async {
            crate::retries::clear(id).await?;
            Ok(store::open_cancel_attempt(id).await?)
        })
        .await?;
    }
    // No start attempt still running may bind, wait, retry or release the reservation once the task ends.
    tasks::transaction(async { Ok(store::invalidate_attempt(id).await?) }).await?;
    let merged = task.merged_at.is_some();
    let already_completed = tasks::status_of(&task)? == TaskStatus::Completed;
    // Completion requires a confirmed merge (`auto_merge: on`) or a published ready pull request (`auto_merge: off`).
    // Nothing is ever published on the way out.
    if matches!(end, End::Complete)
        && !already_completed
        && !crate::merged::ready_to_complete(&task).await?
    {
        return Err(crate::merged::not_completable_refusal(&task).await?);
    }
    let binding = store::task_instance(id).await?;
    // A task ending while it holds a slot frees it once its VM is gone; one that only queued holds none.
    let slot_host = binding
        .as_ref()
        .filter(|binding| binding.slot_held)
        .and_then(|binding| binding.host.clone());
    let instance = match &binding {
        Some(binding) => cleanup_instance(&**worker, task.project_id, binding)
            .await?
            .map(|instance| (binding, instance)),
        None => None,
    };

    if matches!(end, End::Complete) {
        if !already_completed {
            // Cancel any in-flight Project check before completing (for example when `task:complete` runs on a
            // held-merge task in `Step::Checking`).
            check::cancel(&**worker, id).await?;
            if let Some((binding, instance)) = instance
                && check != teardown::Check::Skip
            {
                teardown::guard(worker, &task, binding, instance, end, check).await?;
            }
            if let Some((_, instance)) = instance {
                snapshot_before_end(&**worker, &task, instance, end).await;
            }
            // Mark the task completed immediately before slow or offline Instance removal, keeping the
            // `task_instances` row until `instance.destroy` confirms the Instance gone.
            let instance_row = if instance.is_some() {
                store::InstanceRow::Keep
            } else {
                store::InstanceRow::Remove
            };
            let first = commit_end(worker, &task, TaskStatus::Completed, instance_row).await?;
            if first {
                after_end_commit(worker, &task, TaskStatus::Completed).await;
            }
        }
        if let Some((_, instance)) = instance {
            if let Err(error) = destroy_instance(&**worker, instance).await {
                let cause = if merged || merged_now(id).await? {
                    CleanupCause::Merged
                } else {
                    CleanupCause::Completed
                };
                if asked == Asked::ExhaustedCleanup {
                    cleanup_failed_exhausted(id, cause, &error).await?;
                } else {
                    let node = cleanup_node(&**worker, instance).await;
                    cleanup_failed(id, cause, &error, node.as_deref()).await?;
                }
                return Err(error);
            }
            tasks::transaction(async {
                store::finish_cleanup(id, Utc::now()).await?;
                workflow::changed(id).await
            })
            .await?;
            if slot_host.is_some() {
                queue::wake(worker).await;
            }
        } else if already_completed
            && (binding.is_some()
                || task
                    .attention
                    .as_ref()
                    .is_some_and(|a| a.reason == AttentionReason::CleanupFailed))
        {
            tasks::transaction(async {
                store::finish_cleanup(id, Utc::now()).await?;
                workflow::changed(id).await
            })
            .await?;
            if slot_host.is_some() {
                queue::wake(worker).await;
            }
        } else if !already_completed && slot_host.is_some() {
            queue::wake(worker).await;
        }
        return Ok(());
    }

    // Cancel any in-flight Project check before destroying the Instance.
    check::cancel(&**worker, id).await?;
    let guard = async |task: &Row| match instance {
        Some((binding, instance)) if check != teardown::Check::Skip => {
            teardown::guard(worker, task, binding, instance, end, check).await
        }
        _ => Ok(()),
    };
    guard(&task).await?;
    if cancels && check != teardown::Check::Skip {
        // An earlier hold is settled. It must not outlive a restart after the close: the reconciliation of the closed
        // pull request finishes this cancel, and leaves a held one to a person.
        teardown::release_hold(id).await?;
    }
    if cancels && settle_pull_request(worker, &task, PullRequestStep::Close).await? {
        // An agent may have committed while GitHub closed the pull request. The task is read again too: the hold it was
        // loaded with is cleared, and a guard that still saw it would refuse without recording its own.
        guard(&group(id).await?).await?;
    }
    if let Some((_, instance)) = instance {
        // Nothing can hold the end any more: the Project's reservation goes now, before the slow removal of the
        // Instance, and only if this task owns it. Without an Instance, `store::end` below gives it back.
        crate::reservation::release(id).await?;
        snapshot_before_end(&**worker, &task, instance, end).await;
        let removed = destroy_instance(&**worker, instance).await;
        if let Err(error) = removed {
            // A merge recorded while a cancel ran wins: complete the task immediately and retry cleanup in background.
            if merged || merged_now(id).await? {
                let first = commit_end(
                    worker,
                    &task,
                    TaskStatus::Completed,
                    store::InstanceRow::Keep,
                )
                .await?;
                if first {
                    after_end_commit(worker, &task, TaskStatus::Completed).await;
                }
                if asked == Asked::ExhaustedCleanup {
                    cleanup_failed_exhausted(id, CleanupCause::Merged, &error).await?;
                } else {
                    let node = cleanup_node(&**worker, instance).await;
                    cleanup_failed(id, CleanupCause::Merged, &error, node.as_deref()).await?;
                }
            }
            return Err(error);
        }
    }
    // A merge recorded while a cancel tore the task down wins: the task ends completed, with its merge evidence.
    let status = if merged_now(id).await? {
        TaskStatus::Completed
    } else {
        TaskStatus::Cancelled
    };
    let first = commit_end(worker, &task, status, store::InstanceRow::Remove).await?;
    if slot_host.is_some() {
        // The release committed with the end of the task; now the Mac FIFO may start the next start.
        queue::wake(worker).await;
    }
    if first {
        after_end_commit(worker, &task, status).await;
    }
    Ok(())
}

/// Commits the task's terminal status in one transaction. Returns whether the task was open until now.
async fn commit_end(
    worker: &Arc<dyn Host>,
    task: &Row,
    status: TaskStatus,
    instance: store::InstanceRow,
) -> HostResult<bool> {
    let id = task.id;
    let (ended, result) = match status {
        TaskStatus::Cancelled => (TaskEnd::Cancelled, TaskResult::Cancelled),
        _ => (TaskEnd::Completed, TaskResult::Completed),
    };
    tasks::transaction(async {
        // A wake that waited for slots reserved its node: the end reopens it.
        crate::wake::retire(worker, id).await?;
        let first = store::end_keeping_instance(id, status, Utc::now(), instance).await?;
        if first {
            worker.task_ended(id, ended).await?;
        }
        workflow::stop(id).await?;
        workflow::changed(id).await?;
        if first {
            let ended = counts::ended(id, task.project_id, result).await?;
            worker.count_ended_task(&ended).await?;
        }
        Ok(first)
    })
    .await
}

/// Post-commit work once a task enters a terminal status for the first time.
async fn after_end_commit(worker: &Arc<dyn Host>, task: &Row, status: TaskStatus) {
    let id = task.id;
    // The task's final status committed: the tasks that wait for it are looked at again, oldest ready first.
    dependencies::released(worker, id).await;
    if status == TaskStatus::Completed
        && let Some(owner) = &task.owner
    {
        if let Err(error) = crate::owner::merged(worker, owner).await {
            tracing::warn!(
                task = id,
                code = error.code,
                "Could not advance the owner's next task after completion"
            );
        }
    } else if let Err(error) = crate::owner::resume_free(worker).await {
        tracing::warn!(
            task = id,
            code = error.code,
            "Could not resume the owner's next task"
        );
    }
    crate::relay::changed(&**worker).await;
    // A shared repair of a red base branch ends with its task, so a later failure of the same check opens a new one.
    if let Err(error) = crate::PullRequestReactions
        .finish_repairs(&**worker, task.project_id)
        .await
    {
        tracing::warn!(
            project = task.project_id,
            code = error.code,
            "Could not end the Project's finished shared repairs"
        );
    }
    if let Ok(listener) =
        laravel::resolve::<dyn orbit_extension::task_groups::TaskGroupFinished>().await
        && let Err(error) = listener
            .task_group_finished(&**worker, task.project_id)
            .await
    {
        tracing::warn!(
            project = task.project_id,
            code = error.code,
            "Task group end notification failed"
        );
    }
}

/// What a cancel does with the task's published pull request.
#[derive(Clone, Copy)]
enum PullRequestStep {
    /// Reads it before anything of the task changes: GitHub that cannot be reached refuses with `github.unavailable` and
    /// leaves the task, its start attempt, its Project check, its Instance and its slot as they were, also with `force`.
    Read,
    /// Closes it, taken out of the merge queue when it is queued, once the task's work is safe. GitHub that cannot be
    /// reached now refuses too, and leaves the pull request open and the task with its Instance.
    Close,
}

/// Takes one `step` with the published pull request of a cancelled task (`task/cancel`), and answers whether there is one.
/// A pull request GitHub shows merged into the default branch wins at either step: its merge is recorded, its end is
/// scheduled as the merged webhook's would be, and the cancel is refused with `tasks.not_cancellable`.
async fn settle_pull_request(
    worker: &Arc<dyn Host>,
    task: &Row,
    step: PullRequestStep,
) -> HostResult<bool> {
    let Some(pull) = crate::publish::pull_request(task.id).await? else {
        return Ok(false);
    };
    let queue = crate::conflict::merge_queue().await?;
    let live = match step {
        PullRequestStep::Read => {
            queue
                .cancellable_pull_request(task.project_id, pull.number)
                .await?
        }
        PullRequestStep::Close => {
            queue
                .close_pull_request(task.project_id, pull.number)
                .await?
        }
    };
    if let PullRequestState::Merged(merged) = live
        && crate::merged::record_live(worker, task.project_id, task.id, &merged).await?
    {
        crate::merged::schedule(task.id).await;
        return Err(Refusal::conflict(
            "tasks.not_cancellable",
            "The task's pull request merged while it was being cancelled. The merge is the task's result; it ends with task:complete.",
        ));
    }
    Ok(true)
}

/// Takes the last usage reading and captures the agents' histories once [`teardown::guard`] found its work safe or the
/// end was forced. Both run only on a task instance that is awake now: a sleeping one is woken only by the one safety
/// wake of the unsaved-work check, never for them; it keeps the usage and history saved at park. Neither ever fails or
/// holds up completion or destroy.
async fn snapshot_before_end(host: &dyn Host, task: &Row, instance: i64, end: End) {
    if let Some(id) = awake(host, instance).await {
        if tasks::status_of(task).is_ok_and(|status| !status.ended())
            && let Err(error) = workflow::complete(host, task.id, id).await
        {
            tracing::warn!(
                task = task.id,
                ?end,
                code = error.code,
                "Could not take the last usage reading before the task Instance was removed"
            );
        }
        crate::capture::snapshot(
            host,
            task.id,
            id,
            tokio::time::Instant::now() + crate::capture::DEADLINE,
        )
        .await;
    }
}

/// Destroys the task's Instance via core destroy (which runs extension teardown, including the AI Router key, before
/// deleting the Instance row).
async fn destroy_instance(host: &dyn Host, instance: i64) -> HostResult<()> {
    if let Some(operation) = host.instance_destroy(instance).await? {
        wait(host, operation).await?;
    }
    Ok(())
}

/// The task instance's ID when it is awake now; `None` when it sleeps, is gone or cannot be read.
async fn awake(host: &dyn Host, instance: i64) -> Option<u64> {
    let id = u64::try_from(instance).ok()?;
    match host.instance(instance).await {
        Ok(facts) => facts
            .is_some_and(|facts| facts.power == "awake")
            .then_some(id),
        Err(error) => {
            tracing::warn!(
                instance,
                code = error.code,
                "Could not read the task Instance before its removal"
            );
            None
        }
    }
}

/// Whether task `id` has recorded merge evidence now.
async fn merged_now(id: i64) -> HostResult<bool> {
    Ok(store::get(id)
        .await?
        .is_some_and(|row| row.merged_at.is_some()))
}

/// A metadata failure must never hide the removal failure or prevent other tasks from retrying.
pub(crate) async fn cleanup_node(host: &dyn Host, instance: i64) -> Option<String> {
    match host.instance(instance).await {
        Ok(facts) => facts.map(|facts| facts.node),
        Err(error) => {
            tracing::warn!(
                instance,
                code = error.code,
                "Could not read the task Instance's node for cleanup"
            );
            None
        }
    }
}

/// Why a completed task entered asynchronous Instance cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupCause {
    Merged,
    Completed,
}

fn cleanup_message(cause: CleanupCause, error: &str) -> String {
    let mut message = String::from(match cause {
        CleanupCause::Merged => {
            "The pull request merged, but the task Instance could not be removed"
        }
        CleanupCause::Completed => "The task completed, but the task Instance could not be removed",
    });
    let detail = error.trim_end();
    if !detail.is_empty() {
        message.push_str(": ");
        message.push_str(detail);
    }
    if !detail.ends_with(['.', '!', '?']) {
        message.push('.');
    }
    message.push_str(" Use task:complete to retry.");
    message
}

/// Flags a completed task whose Instance could not be removed and records its automatic retry.
async fn cleanup_failed(
    id: i64,
    cause: CleanupCause,
    error: &Refusal,
    node: Option<&str>,
) -> HostResult<()> {
    let message = cleanup_message(cause, &error.message);
    tasks::transaction(async {
        store::flag(
            id,
            AttentionReason::CleanupFailed,
            Some(&message),
            Utc::now(),
        )
        .await?;
        crate::retries::record(id, crate::retries::RetryKind::Cleanup, &error.message, node)
            .await?;
        workflow::changed(id).await
    })
    .await
}

/// Keeps `cleanup_failed` flagged with the exhausted notice after a node-return attempt fails, without inserting a
/// retry row that would re-arm backoff or flicker owner failure notifications.
async fn cleanup_failed_exhausted(id: i64, cause: CleanupCause, error: &Refusal) -> HostResult<()> {
    let message = format!(
        "{} {}",
        cleanup_message(cause, &error.message),
        crate::retries::EXHAUSTED
    );
    tasks::transaction(async {
        store::flag(
            id,
            AttentionReason::CleanupFailed,
            Some(&message),
            Utc::now(),
        )
        .await?;
        workflow::changed(id).await
    })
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

/// The refusal of a start whose Instance Operation failed.
pub(crate) const INSTANCE_FAILED: &str = "tasks.instance_operation_failed";

fn failed(operation: OperationFacts) -> Refusal {
    Refusal::conflict(
        INSTANCE_FAILED,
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

/// The receipt skill and helper: installed when a task Instance is created, and made current before each agent turn and
/// when a macOS one wakes.
pub(crate) fn receipt_files() -> Vec<AgentHomeFile> {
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
mod base_recheck;

#[cfg(test)]
mod tests {
    use super::{Start, Trigger, should_rewake_linux_capacity};

    #[test]
    fn cleanup_message_ends_the_failure_sentence_once() {
        for (detail, ending) in [
            ("  ", "."),
            ("Offline", ": Offline."),
            ("Offline.  ", ": Offline."),
            ("Offline!", ": Offline!"),
            ("Offline?", ": Offline?"),
        ] {
            assert_eq!(
                super::cleanup_message(super::CleanupCause::Merged, detail),
                format!(
                    "The pull request merged, but the task Instance could not be removed{ending} Use task:complete to retry."
                )
            );
            assert_eq!(
                super::cleanup_message(super::CleanupCause::Completed, detail),
                format!(
                    "The task completed, but the task Instance could not be removed{ending} Use task:complete to retry."
                )
            );
        }
    }

    #[test]
    fn a_start_names_no_node_core_places_every_linux_copy() {
        for body in [
            &br#"{"destination": {"node": "dev-2"}}"#[..],
            br#"{"destination": null}"#,
            br#"{"node": "dev"}"#,
        ] {
            assert_eq!(
                Start::parse(body).unwrap_err().code,
                "validation_failed",
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn a_start_sets_no_model_policy() {
        for body in [
            &br#"{"allowed_models": ["claude-opus-5-5"]}"#[..],
            br#"{"max_requests": 7}"#,
            br#"{"max_requests": null, "guidance": "Try again."}"#,
        ] {
            let error = Start::parse(body).unwrap_err();
            assert_eq!((error.status, error.code), (422, "validation_failed"));
        }
        assert!(Start::parse(b"").unwrap().guidance.is_none());
    }

    #[test]
    fn guidance_is_trimmed_bounded_text() {
        let parse = |guidance: serde_json::Value| {
            Start::parse(
                serde_json::json!({ "guidance": guidance })
                    .to_string()
                    .as_bytes(),
            )
        };
        let longest = "é".repeat(super::GUIDANCE_MAX);
        let start = parse(format!(" \n{longest}\t").into()).unwrap();
        assert_eq!(start.guidance.as_deref(), Some(longest.as_str()));
        for refused in [
            "".into(),
            " \n\t".into(),
            format!("{longest}e").into(),
            serde_json::Value::Null,
            7.into(),
            serde_json::json!(["Try again."]),
        ] {
            let error = parse(refused).unwrap_err();
            assert_eq!((error.status, error.code), (422, "validation_failed"));
        }
    }

    #[test]
    fn task_review_boundary_rejects_operator_evidence() {
        for body in [
            &br#"{"evidence":"proof passed"}"#[..],
            &br#"{"evidence": " \n"}"#[..],
            br#"{"evidence": 7}"#,
            br#"{"evidence": null}"#,
        ] {
            assert_eq!(
                Start::parse(body).unwrap_err().code,
                "validation_failed",
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn linux_capacity_rewake_guard_covers_requested_and_resumed_without_drain_spin() {
        // Non-drain callers re-wake only when a capacity wakeup happened during the refusal->commit window.
        assert!(!should_rewake_linux_capacity(
            Trigger::Requested,
            Some(4),
            4
        ));
        assert!(should_rewake_linux_capacity(Trigger::Requested, Some(4), 5));
        assert!(!should_rewake_linux_capacity(Trigger::Resumed, Some(4), 4));
        assert!(should_rewake_linux_capacity(Trigger::Resumed, Some(4), 5));
        assert!(!should_rewake_linux_capacity(Trigger::Resumed, None, 5));

        // The single drain worker never re-wakes itself: any concurrent wakeup already stores a Notify permit.
        assert!(!should_rewake_linux_capacity(
            Trigger::LinuxDrain,
            Some(4),
            4
        ));
        assert!(!should_rewake_linux_capacity(
            Trigger::LinuxDrain,
            Some(4),
            5
        ));
    }
}
