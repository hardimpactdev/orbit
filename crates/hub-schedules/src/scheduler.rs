//! The Hub's own scheduler: starts every Project schedule whose target the Hub runs itself, at the times its calendar
//! names. A `command` never starts here, because the systemd timers of its Schedules are the only thing that fires it.
//!
//! A start has two steps, so a Hub that stops between them neither loses a run nor starts one twice:
//!
//! 1. [`claim`] records the run as `queued` for its calendar time and moves `next_run_at` on, in one transaction. A
//!    calendar time is claimed once. Times that passed while the Hub was away give one run, for the oldest of them.
//! 2. [`dispatch`] starts the Operation or creates the task. Its record names the run, and the run links it, in one
//!    transaction. Its end ends the run ([`sdb::finish_operation_run`], [`sdb::finish_task_run`]).
//!
//! The Hub runs no workflow and calls nobody that does. The run of a `workflow` stays `queued` until someone claims it, or
//! until its `queue_expires_at`. Its claim, end and recovery are in `orbit_hub_instances::api::instances::schedule_runs`.
//!
//! [`recover`] finishes at boot what the last Hub left between or after them. `project:schedule:run` takes the same two
//! steps ([`run_now`]).

use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_extension::task_groups::{ScheduledTask, TaskEnd, TaskGroups};
use orbit_hub_core::{api::transaction, operations::kinds::SCHEDULABLE};

use crate::{
    AppState,
    api::{ApiError, ApiResult, schedules::RUN_ACTIVE},
    db::{
        self,
        schedules::{
            self as sdb, Closing, Concurrency, ProjectSchedule, ProjectScheduleRun,
            ProjectScheduleSpec, RunTrigger, WorkflowRun, run_status, workflow::Phase,
        },
    },
};

/// How often the Hub looks for due Project schedules: the most a run starts late.
pub const TICK: Duration = Duration::from_secs(15);

/// The code of a run that a Hub restart ended.
const INTERRUPTED: &str = "schedule.interrupted";
/// The extension that a `task` needs.
const TASKS: &str = "tasks";
const NOT_STARTED: &str = "The run did not start.";
const GONE: &str = "The task of this run is gone.";

/// Starts what is due, for as long as the Hub runs. [`recover`] goes first.
pub async fn run(state: AppState) {
    loop {
        tick(&state, Utc::now()).await;
        tokio::time::sleep(TICK).await;
    }
}

/// Starts every Project schedule due at `now`. One that fails holds up no other.
pub async fn tick(state: &AppState, now: DateTime<Utc>) {
    let due = match sdb::due_project_schedules(now).await {
        Ok(due) => due,
        Err(error) => {
            tracing::error!(%error, "could not read the due Project schedules");
            return;
        }
    };
    for id in due {
        match claim(&id, now).await {
            Ok(Some((definition, run))) if run.status == run_status::QUEUED => {
                start(state, &definition, &run).await;
            }
            // Skipped, or another tick was first.
            Ok(_) => {}
            Err(error) => {
                tracing::error!(%error, project_schedule = %id, "could not claim a due Project schedule");
            }
        }
    }
}

/// Records the run of the calendar time Project schedule `id` waits for, and moves it on to the first one after `now`.
/// `None` when it is not due, or no longer.
async fn claim(
    id: &str,
    now: DateTime<Utc>,
) -> db::Result<Option<(ProjectSchedule, ProjectScheduleRun)>> {
    db::transaction(async |_| {
        let Some(definition) = sdb::project_schedule_by_id(id).await? else {
            return Ok(None);
        };
        let Some(slot) = definition.runs.next_run_at.filter(|slot| *slot <= now) else {
            return Ok(None);
        };
        if !sdb::advance_project_schedule(id, slot, definition.next_run(now)).await? {
            return Ok(None);
        }
        let run = record(&definition, RunTrigger::Scheduled, Some(slot), None, now).await?;
        Ok(run.map(|run| (definition, run)))
    })
    .await
}

/// Records a new run in the caller's transaction: `queued`, or `skipped` when `concurrency` forbids it beside an open
/// one. `None` when the calendar time or the key has a run.
async fn record(
    definition: &ProjectSchedule,
    trigger: RunTrigger,
    slot: Option<DateTime<Utc>>,
    key: Option<&str>,
    now: DateTime<Utc>,
) -> db::Result<Option<ProjectScheduleRun>> {
    let open = match definition.concurrency {
        Concurrency::Forbid => sdb::open_hub_run(&definition.id).await?,
        Concurrency::Allow => None,
    };
    let mut run = ProjectScheduleRun {
        id: uuid::Uuid::new_v4().to_string(),
        project_schedule_id: definition.id.clone(),
        trigger,
        scheduled_for: slot,
        idempotency_key: key.map(str::to_owned),
        status: run_status::QUEUED.into(),
        summary: None,
        error: None,
        error_code: None,
        schedule_id: None,
        operation_id: None,
        task_id: None,
        workflow_run_id: None,
        created_at: now,
        started_at: None,
        finished_at: None,
        workflow: queue(&definition.spec, now),
    };
    if let Some(open) = open {
        run.status = run_status::SKIPPED.into();
        if let Some(workflow) = &mut run.workflow {
            workflow.lifecycle_phase = Phase::Terminal;
            workflow.queue_expires_at = None;
        }
        // The task of an Operation is the Operation's. A run without one created its task itself.
        run.task_id = open.task_id.filter(|_| open.operation_id.is_none());
        run.operation_id = open.operation_id;
        run.summary = Some("An earlier run has not ended.".into());
        run.error_code = Some(RUN_ACTIVE.into());
        run.finished_at = Some(now);
    }
    Ok(sdb::insert_project_schedule_run(&run).await?.then_some(run))
}

/// How the run of a `workflow` waits, recorded at `now`: as long as the workflow may then take.
fn queue(spec: &ProjectScheduleSpec, now: DateTime<Utc>) -> Option<WorkflowRun> {
    let ProjectScheduleSpec::Workflow {
        timeout_seconds,
        publish_branch,
        ..
    } = spec
    else {
        return None;
    };
    let expires = now + chrono::TimeDelta::seconds(*timeout_seconds);
    Some(WorkflowRun::queued(expires, publish_branch.clone()))
}

/// Refuses a Project that may have no `workflow` whose result goes to `publish_branch`: it is published through the GitHub
/// App, and never to the default branch, which can have changed since the Project schedule was saved.
pub async fn check_workflow(project: i64, publish_branch: Option<&str>) -> ApiResult<()> {
    let project = db::projects::get_project_by_id(project)
        .await?
        .ok_or_else(|| ApiError::not_found("Project"))?;
    if project.source_access == "gh_cli" {
        return Err(ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "tasks.github_app_required",
            "Workflows publish through the GitHub App, and this Project reads its repository through the GitHub CLI.",
        ));
    }
    if publish_branch.is_some()
        && db::instances::default_branch(&project).await?.as_deref() == publish_branch
    {
        return Err(ApiError::conflict(
            "workflow.publish_branch_default",
            "The publish_branch of this workflow is the Project's default branch.",
        ));
    }
    Ok(())
}

/// Starts what queued `run` is for. A refusal leaves the run `queued` for the caller to end.
async fn dispatch(
    state: &AppState,
    definition: &ProjectSchedule,
    run: &ProjectScheduleRun,
) -> ApiResult<()> {
    match &definition.spec {
        ProjectScheduleSpec::Operation { operation, .. } => {
            start_operation(state, definition.project_id, operation, run).await
        }
        ProjectScheduleSpec::Task { task, .. } => {
            create_task(definition.project_id, task, run).await
        }
        // It is queued already. Its workflow comes for it.
        ProjectScheduleSpec::Workflow { publish_branch, .. } => {
            check_workflow(definition.project_id, publish_branch.as_deref()).await
        }
        ProjectScheduleSpec::Command { .. } => Err(unsupported()),
    }
}

/// Creates the task of queued `run` and links it, in one transaction. A task that already names the run is linked
/// instead, so a run never has two.
async fn create_task(
    project: i64,
    task: &ScheduledTask,
    run: &ProjectScheduleRun,
) -> ApiResult<()> {
    let groups = laravel::resolve::<dyn TaskGroups>().await?;
    transaction(async || {
        let id = if let Some(id) = groups.scheduled(project, &run.id).await? {
            id
        } else {
            if !db::extensions::is_enabled(TASKS).await? {
                return Err(orbit_hub_core::extensions::disabled(TASKS));
            }
            groups.create_scheduled(project, &run.id, task).await?
        };
        let now = Utc::now();
        if !sdb::link_task_run(&run.id, id, now).await? {
            // Takes a new task back.
            return Err(ApiError::conflict(
                INTERRUPTED,
                "The run ended before its task was created.",
            ));
        }
        if let Some(end) = groups.ended(id).await? {
            sdb::finish_task_run(id, end, now).await?;
        }
        Ok(())
    })
    .await
}

/// Starts the Operation of queued `run`, or skips the run when that Operation already runs for something else.
async fn start_operation(
    state: &AppState,
    project: i64,
    operation: &str,
    run: &ProjectScheduleRun,
) -> ApiResult<()> {
    let Some(start) = state
        .hooks
        .start_scheduled_operation
        .filter(|_| SCHEDULABLE.contains(&operation))
    else {
        return Err(unsupported());
    };
    let Err(refused) = start(state, operation, project, run).await else {
        return Ok(());
    };
    let body = refused.body();
    let Some(active) = body["error"]["details"]["operation_id"].as_str() else {
        return Err(refused);
    };
    let skipped = Closing::Skipped {
        active: Some(active),
        code: refused.code,
        summary: "The same Operation was already running.",
    };
    Ok(sdb::close_run(run, skipped, Utc::now()).await?)
}

fn unsupported() -> ApiError {
    ApiError::conflict(
        "schedule.target_unsupported",
        "The Hub does not start this target.",
    )
}

/// [`dispatch`] without a caller to answer: a refusal ends the run `failed`.
async fn start(state: &AppState, definition: &ProjectSchedule, run: &ProjectScheduleRun) {
    let Err(refused) = dispatch(state, definition, run).await else {
        return;
    };
    tracing::warn!(code = refused.code, project_schedule = %definition.id, run = %run.id, "a Project schedule run did not start");
    fail(run, refused.code, NOT_STARTED, &refused.message).await;
}

async fn fail(run: &ProjectScheduleRun, code: &str, summary: &str, error: &str) {
    let closed = db::transaction(async |_| {
        sdb::close_run(
            run,
            Closing::Failed {
                code,
                summary,
                error,
            },
            Utc::now(),
        )
        .await
    })
    .await;
    if let Err(error) = closed {
        tracing::error!(%error, run = %run.id, "could not end a Project schedule run");
    }
}

/// Starts one run by request, also while the Project schedule is disabled. The same `key` answers the run it recorded
/// before. A refused request records nothing.
pub async fn run_now(
    state: &AppState,
    definition: &ProjectSchedule,
    key: Option<&str>,
) -> ApiResult<ProjectScheduleRun> {
    let (state, definition) = (state.clone(), definition.clone());
    let key = key.map(str::to_owned);
    // Runs to its end when the caller hangs up: a run left `queued` would hold up every later one.
    laravel::task::spawn(async move { request(&state, &definition, key.as_deref()).await })
        .await
        .map_err(|error| ApiError::from(laravel::Error::msg(error.to_string())))?
}

async fn request(
    state: &AppState,
    definition: &ProjectSchedule,
    key: Option<&str>,
) -> ApiResult<ProjectScheduleRun> {
    let (run, new) = transaction(async || {
        if let Some(key) = key
            && let Some(run) = sdb::project_schedule_runs_for_key(&definition.id, key)
                .await?
                .pop()
        {
            return Ok((run, false));
        }
        let run = record(definition, RunTrigger::Manual, None, key, Utc::now())
            .await?
            .ok_or_else(|| laravel::Error::msg("the run is already recorded"))?;
        Ok((run, true))
    })
    .await?;
    if !new || run.status != run_status::QUEUED {
        return Ok(run);
    }
    if let Err(refused) = dispatch(state, definition, &run).await {
        sdb::withdraw_run(&run.id).await?;
        return Err(refused);
    }
    sdb::get_project_schedule_run(&run.id)
        .await?
        .ok_or_else(|| ApiError::not_found("the Project schedule was destroyed"))
}

/// Brings every run the last Hub left open in line with its Operation or task, before the first [`tick`] and after the
/// interrupted Operations ended. Without this, `forbid` would wait forever for a run nothing will end.
pub async fn recover(state: &AppState) -> db::Result<()> {
    for run in sdb::open_hub_runs().await? {
        if let Err(error) = recover_run(state, &run).await {
            tracing::error!(code = error.code, run = %run.id, "could not recover a Project schedule run");
        }
    }
    Ok(())
}

async fn recover_run(state: &AppState, run: &ProjectScheduleRun) -> ApiResult<()> {
    let Some(definition) = sdb::project_schedule_by_id(&run.project_schedule_id).await? else {
        return Ok(());
    };
    // Once it is queued, only the end of its repair task is the scheduler's. The task owns the Instance, so nothing is
    // destroyed.
    if let Some(workflow) = &run.workflow {
        if workflow.lifecycle_phase == Phase::HandedOff
            && let Some(task) = run.task_id
        {
            let groups = laravel::resolve::<dyn TaskGroups>().await?;
            match groups.ended(task).await? {
                Some(TaskEnd::Deleted) => fail(run, sdb::TASK_DELETED, GONE, GONE).await,
                Some(end) => finish_task(task, end).await?,
                None => {}
            }
        }
        return Ok(());
    }
    if let Some(id) = &run.operation_id {
        let operation = match id.parse() {
            Ok(id) => db::get_operation(id).await?,
            Err(_) => None,
        };
        match operation {
            Some(op) => db::transaction(async |_| sdb::finish_operation_run(&op).await).await?,
            None => {
                let gone = "The Operation of this run is gone.";
                fail(run, INTERRUPTED, gone, gone).await;
            }
        }
        return Ok(());
    }
    let mut started = false;
    match &definition.spec {
        ProjectScheduleSpec::Operation { operation, .. } => {
            if let Some(op) = sdb::operation_of_run(&run.id, operation).await? {
                return Ok(db::transaction(async |_| {
                    sdb::link_operation_run(&run.id, &op).await?;
                    sdb::finish_operation_run(&op).await
                })
                .await?);
            }
        }
        ProjectScheduleSpec::Task { .. } => {
            let groups = laravel::resolve::<dyn TaskGroups>().await?;
            let created = groups.scheduled(definition.project_id, &run.id).await?;
            if let Some(task) = run.task_id {
                // A later task can have the ID of a deleted one, so the task has to name this run.
                if created != Some(task) {
                    fail(run, sdb::TASK_DELETED, GONE, GONE).await;
                } else if let Some(end) = groups.ended(task).await? {
                    finish_task(task, end).await?;
                }
                return Ok(());
            }
            // Its task is linked also while the Project schedule is disabled.
            started = created.is_some();
        }
        ProjectScheduleSpec::Command { .. } | ProjectScheduleSpec::Workflow { .. } => {}
    }
    if started || definition.enabled {
        start(state, &definition, run).await;
    } else {
        let error =
            "The Hub restarted before this run started, and the Project schedule is disabled.";
        fail(run, INTERRUPTED, NOT_STARTED, error).await;
    }
    Ok(())
}

async fn finish_task(task: i64, end: TaskEnd) -> db::Result<()> {
    db::transaction(async |_| sdb::finish_task_run(task, end, Utc::now()).await).await
}

#[cfg(test)]
mod tests;
