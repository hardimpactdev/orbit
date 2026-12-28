//! Schedule routes: one shell command on a systemd calendar in an Instance's container.
//!
//! Schedules run in Instance containers. The command is encrypted at rest and shown by the
//! HTTP detail endpoint. Lists, MCP results, Operation records and events omit it.

use axum::{
    Extension, Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_proto::rpc::{ScheduleLogs, ScheduleLogsReply};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use crate::validation::schedule::{MAX_COMMAND_BYTES, MAX_TIMEOUT, check_spec, valid_name};

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{
        instances::{self as idb, status as instance_status},
        schedules::{
            self as sdb, Concurrency, ProjectSchedule, ProjectScheduleRun, RunTrigger, Schedule,
            TargetKind, desired, run_status, status,
        },
    },
    operations::{self, schedules as ops},
    redact, scheduler,
};

pub const DEFAULT_TIMEOUT: i64 = 3600;
pub const DEFAULT_LOG_LINES: u32 = 100;
pub const MAX_LOG_LINES: u32 = 1000;
/// The code of a run that `concurrency` `forbid` skipped.
pub const RUN_ACTIVE: &str = "schedule.run_active";
const INSTANCE: &str = "instance";
const NODE: &str = "node";

pub fn routes(route: &mut super::Api<'_>) {
    route.get("schedule:list", "/schedules", list);
    route.post("schedule:create", "/schedules", create);
    route.get("schedule:show", "/schedules/{schedule}", show);
    route.delete("schedule:destroy", "/schedules/{schedule}", destroy);
    route.post("schedule:enable", "/schedules/{schedule}/enable", enable);
    route.post("schedule:disable", "/schedules/{schedule}/disable", disable);
    route.post("schedule:run", "/schedules/{schedule}/run", run);
    route.get("schedule:logs", "/schedules/{schedule}/logs", logs);
}

fn invalid(code: &'static str, message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

/// The Schedule as the API shows it; `with_command: false` leaves the command out (lists), as Orbit's `ScheduleData`.
fn view(s: &Schedule, with_command: bool) -> Value {
    let mut v = json!({
        "id": s.id,
        "target_type": if s.node.is_some() { NODE } else { INSTANCE },
        "target_id": s.instance_id,
        "instance_id": s.instance_id,
        "node": s.node,
        "working_directory": s.working_directory,
        "user": s.user,
        "project_schedule_id": s.project_schedule_id,
        "name": s.name,
        "calendar": s.calendar,
        "timeout_seconds": s.timeout_seconds,
        "desired_timer_state": s.desired_timer_state,
        "status": s.status,
        "failed_step": s.failed_step,
        "error_code": s.error_code,
        "last_run_at": s.last_run.last_run_at,
        "last_run_status": s.last_run.last_run_status,
        "last_run_exit_code": s.last_run.last_run_exit_code,
        "timer_state": s.last_run.timer_state,
        "created_at": s.created_at,
        "updated_at": s.updated_at,
    });
    if with_command {
        v["command"] = json!(s.command);
    }
    v
}

async fn find(id: &str) -> ApiResult<Schedule> {
    sdb::get(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("schedule {id} not found")))
}

fn state_invalid(message: &str) -> ApiError {
    ApiError::conflict("schedule.state_invalid", message.to_owned())
}

fn busy(s: &Schedule) -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        format!("schedule {} has an Operation running", s.id),
    )
}

// ---- list and show ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    target_type: Option<String>,
    target_id: Option<i64>,
    node: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Schedules ordered by name, then id, without their commands.
async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    if q.target_type
        .as_deref()
        .is_some_and(|t| !matches!(t, INSTANCE | NODE))
        || q.node.is_some() && (q.target_id.is_some() || q.target_type.as_deref() == Some(INSTANCE))
        || q.target_id.is_some() && q.target_type.as_deref() == Some(NODE)
    {
        return Err(invalid(
            "schedule.target_invalid",
            "The Schedule target is invalid.",
        ));
    }
    let after = match q.cursor.as_deref().map(decode_cursor).transpose()? {
        None => None,
        Some(c) => Some(
            c.split_once('\n')
                .map(|(n, i)| (n.to_owned(), i.to_owned()))
                .ok_or_else(|| ApiError::validation("cursor", "invalid cursor"))?,
        ),
    };
    let filter = sdb::Filter {
        instance_id: q.target_id,
        node: q.node,
        target_type: q.target_type,
        after,
    };
    let mut rows = sdb::list(&filter, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last()
            .map(|s| encode_cursor(&format!("{}\n{}", s.name, s.id)))
    } else {
        None
    };
    Ok(page(
        rows.iter().map(|s| view(s, false)).collect::<Vec<_>>(),
        next,
    ))
}

async fn show(
    Path(id): Path<String>,
    tool: Option<Extension<crate::validation::ToolCall>>,
) -> ApiResult {
    Ok(data(view(&find(&id).await?, tool.is_none())))
}

// ---- create ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    target_type: String,
    target_id: Option<i64>,
    node: Option<String>,
    working_directory: Option<String>,
    user: Option<String>,
    name: String,
    calendar: String,
    command: String,
    timeout_seconds: Option<i64>,
    start: Option<bool>,
}

/// Starts schedule.create. Sending the same Schedule again (same Instance, name and values) starts its install again;
/// other values under a taken name refuse `schedule.retry_conflict`, as in Orbit.
async fn create(
    state: Inject<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body?;
    let (instance_id, node, working_directory, user) =
        match (b.target_type.as_str(), b.target_id, b.node.as_deref()) {
            (INSTANCE, Some(id), None)
                if id > 0 && b.working_directory.is_none() && b.user.is_none() =>
            {
                (Some(id), None, None, None)
            }
            (NODE, None, Some(node)) => {
                let directory = b.working_directory.as_deref().unwrap_or("/");
                if !directory.starts_with('/') || directory.chars().any(char::is_control) {
                    return Err(ApiError::validation(
                        "working_directory",
                        "Enter an absolute path.",
                    ));
                }
                let user = b.user.as_deref().unwrap_or("orbit");
                if !orbit_proto::is_login_user(user) {
                    return Err(ApiError::validation(
                        "user",
                        "Enter a Linux user name other than root.",
                    ));
                }
                (None, Some(node), Some(directory), Some(user))
            }
            _ => {
                return Err(invalid(
                    "schedule.target_invalid",
                    "Choose an Instance ID or a Node name.",
                ));
            }
        };
    let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    check_spec(&b.name, &b.calendar, &b.command, timeout).map_err(|(c, m)| invalid(c, m))?;
    if let Some(id) = instance_id {
        wait_for_instance(&state, id).await?;
    }
    let (s, op) = super::transaction(async || {
        let (serving, old) = if let Some(node) = node {
            let serving = super::find_node(node).await?;
            super::check_managed_node_eligible(
                &serving,
                "Schedules require a managed Linux Node.",
            )?;
            super::require_named_node_online(&state, node, "schedule.node_unreachable").await?;
            (node.to_owned(), sdb::by_node_name(node, &b.name).await?)
        } else {
            let id = instance_id
                .ok_or_else(|| invalid("schedule.target_invalid", "Choose a Schedule target."))?;
            let i = schedule_instance(id).await?;
            require_active(&i)?;
            release_free(&i).await?;
            (
                i.effective_worker_node().to_owned(),
                sdb::by_name(id, &b.name).await?,
            )
        };
        let now = Utc::now();
        let s = match old {
            Some(s) => {
                require_schedule_free(&state, &s)?;
                let same = s.calendar == b.calendar
                    && s.command == b.command
                    && s.timeout_seconds == timeout
                    && s.working_directory.as_deref() == working_directory
                    && s.user.as_deref() == user;
                if !same {
                    return Err(ApiError::conflict(
                        "schedule.retry_conflict",
                        "A Schedule with this target and name has a different specification.",
                    ));
                }
                if s.status == status::REMOVING {
                    return Err(state_invalid("The Schedule is being removed."));
                }
                Schedule {
                    status: status::PROVISIONING.into(),
                    failed_step: None,
                    error_code: None,
                    updated_at: now,
                    ..s
                }
            }
            None => Schedule {
                id: uuid::Uuid::new_v4().to_string(),
                instance_id,
                node: node.map(str::to_owned),
                working_directory: working_directory.map(str::to_owned),
                user: user.map(str::to_owned),
                project_schedule_id: None,
                name: b.name.clone(),
                calendar: b.calendar.clone(),
                command: b.command.clone(),
                timeout_seconds: timeout,
                desired_timer_state: if b.start.unwrap_or(true) {
                    desired::ENABLED
                } else {
                    desired::DISABLED
                }
                .into(),
                status: status::PROVISIONING.into(),
                failed_step: None,
                error_code: None,
                last_run: Default::default(),
                created_at: now,
                updated_at: now,
            },
        };
        sdb::save(&s).await?;
        let op = record_op(&serving, ops::CREATE, &s).await?;
        Ok((s, op))
    })
    .await?;
    spawn_op(&state, ops::CREATE, &s, op)
}

/// Records the Schedule Operation `kind` inside the caller's admission transaction. Its input names
/// the Schedule and Instance only, never the command.
async fn record_op(node: &str, kind: &str, s: &Schedule) -> ApiResult<crate::db::Operation> {
    let input = json!({"schedule_id": s.id, "instance_id": s.instance_id});
    Ok(operations::record(node, kind, input).await?)
}

/// Spawns the job for a recorded Schedule Operation.
fn spawn_op(
    state: &AppState,
    kind: &str,
    s: &Schedule,
    op: crate::db::Operation,
) -> ApiResult<Response> {
    let job = ops::job(state.clone(), kind, s.id.clone()).expect("a Schedule Operation kind");
    operations::run(state, op.clone(), |_| job);
    Ok(accepted(op))
}

fn instance_busy(instance_id: i64) -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        format!("another Operation holds instance {instance_id}"),
    )
}

/// Waits up to `state.process_admission_wait` while an Instance lifecycle, Process, or Schedule
/// Operation holds `instance_id`, matching Process admission (`api/processes.rs`). Inside the
/// transaction that records the Operation, [`release_free`] checks again.
async fn wait_for_instance(state: &AppState, instance_id: i64) -> ApiResult<()> {
    let kinds = operations::instances::busy_kinds();
    if operations::instances::wait_until_free(
        state,
        instance_id,
        &kinds,
        state.process_admission_wait,
    )
    .await
    {
        Ok(())
    } else {
        Err(instance_busy(instance_id))
    }
}

/// An Instance Operation (a release installs and hands over the Instance's Schedules) holds its Schedules: a change
/// waits until it ended.
async fn release_free(i: &crate::db::instances::Instance) -> ApiResult<()> {
    if crate::operations::instances::busy(i.id, &operations::instances::busy_kinds()).await {
        return Err(instance_busy(i.id));
    }
    Ok(())
}

/// A development Instance's Schedules live in its container, so a sleeping (frozen) Instance
/// refuses every Schedule action with `409 schedule.target_inactive` instead of waiting on
/// `incus exec` (Orbit's `RustContainerSchedule::admit`). It applies to logs and destroy too,
/// which accept any lifecycle status ([`require_active`] is for changes only).
fn require_awake(i: &crate::db::instances::Instance) -> ApiResult<()> {
    if !i.is_production() && i.power != idb::power::AWAKE {
        return Err(ApiError::conflict(
            "schedule.target_inactive",
            format!(
                "instance {} is asleep; wake it before using its Schedules",
                i.id
            ),
        ));
    }
    Ok(())
}

/// A production Instance's units live in its live release.
fn require_release(i: &crate::db::instances::Instance) -> ApiResult<()> {
    if i.is_production() && i.release_live.is_none() {
        return Err(ApiError::conflict(
            "schedule.target_unavailable",
            format!("production Instance {} has no live release yet", i.id),
        ));
    }
    Ok(())
}

/// The Project schedule `s` was recorded from still reaches `i`: it is enabled and names its environment.
async fn require_belongs(s: &Schedule, i: &crate::db::instances::Instance) -> ApiResult<()> {
    if ops::installable(s, i).await? {
        return Ok(());
    }
    Err(ApiError::conflict(
        "schedule.project_schedule_inactive",
        format!(
            "the Project schedule of {} is disabled or does not name {}",
            s.id,
            ops::environment(i)
        ),
    ))
}

/// A change of a Schedule (create, enable, disable, run) needs an `active`, awake Instance
/// (Orbit's `ScheduleTargetResolver` with `requireActive`). Logs and destroy follow Orbit's
/// `forInspection` and `forRemoval` and check only [`require_awake`].
fn require_active(i: &crate::db::instances::Instance) -> ApiResult<()> {
    if i.status != instance_status::ACTIVE {
        return Err(ApiError::conflict(
            "schedule.target_unavailable",
            format!("instance {} is {}", i.id, i.status),
        ));
    }
    require_awake(i)
}

fn require_schedule_free(state: &AppState, schedule: &Schedule) -> ApiResult<()> {
    if state.locks.held_by(&ops::key(&schedule.id), &ops::ALL) {
        return Err(busy(schedule));
    }
    Ok(())
}

async fn schedule_instance(id: i64) -> ApiResult<crate::db::instances::Instance> {
    idb::get(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))
}

async fn admit_placement(
    state: &AppState,
    schedule: &Schedule,
    destroy: bool,
) -> ApiResult<String> {
    require_schedule_free(state, schedule)?;
    if let Some(id) = schedule.instance_id {
        let i = schedule_instance(id).await?;
        if destroy {
            require_awake(&i)?;
        } else {
            require_active(&i)?;
        }
        release_free(&i).await?;
        Ok(i.effective_worker_node().to_owned())
    } else {
        let node = schedule
            .node
            .as_deref()
            .ok_or_else(|| invalid("schedule.target_invalid", "Choose a Schedule target."))?;
        super::require_named_node_online(state, node, "schedule.node_unreachable").await?;
        Ok(node.to_owned())
    }
}

/// Admits a change of an `active` Schedule that no other Operation holds, waiting for any running
/// Operation on its Instance before recording the Operation in one transaction.
async fn admit_active(
    state: &AppState,
    id: &str,
    kind: &str,
    refusal: &str,
) -> ApiResult<(Schedule, crate::db::Operation)> {
    let held = find(id).await?;
    if held.status != status::ACTIVE {
        return Err(state_invalid(refusal));
    }
    if let Some(id) = held.instance_id {
        wait_for_instance(state, id).await?;
    }
    super::transaction(async || {
        let s = find(id).await?;
        if s.status != status::ACTIVE {
            return Err(state_invalid(refusal));
        }
        let node = admit_placement(state, &s, false).await?;
        if kind == ops::ENABLE
            && let Some(id) = s.instance_id
        {
            let i = schedule_instance(id).await?;
            // The next release would leave the timer out again. A development Instance keeps its Schedules.
            if i.is_production() {
                require_belongs(&s, &i).await?;
            }
        }
        let op = record_op(&node, kind, &s).await?;
        Ok((s, op))
    })
    .await
}

async fn enable(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, op) = admit_active(
        &state,
        &id,
        ops::ENABLE,
        "The Schedule cannot be enabled in its current state.",
    )
    .await?;
    spawn_op(&state, ops::ENABLE, &s, op)
}

async fn disable(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, op) = admit_active(
        &state,
        &id,
        ops::DISABLE,
        "Only an active Schedule can be disabled.",
    )
    .await?;
    spawn_op(&state, ops::DISABLE, &s, op)
}

async fn run(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, op) = admit_active(
        &state,
        &id,
        ops::RUN,
        "The Schedule cannot run in its current state.",
    )
    .await?;
    spawn_op(&state, ops::RUN, &s, op)
}

// ---- the timers of a Project schedule ----

/// What enabling or disabling a Project schedule did with one Schedule recorded from it.
#[derive(Debug, Serialize)]
pub struct ProjectTimer {
    pub schedule_id: String,
    pub instance_id: Option<i64>,
    /// The `schedule.enable` or `schedule.disable` Operation it started.
    pub operation_id: Option<uuid::Uuid>,
    /// Why the timer keeps its state instead: the code [`enable`] and [`disable`] refuse with.
    pub skipped: Option<&'static str>,
}

/// Brings the timers of every `active` Schedule recorded from Project schedule `id` to the state just stored for it. An
/// Instance that cannot take the change now (asleep, busy past the admission wait, without a live release when enabling)
/// is skipped and holds up no other, and so is one whose environment the Project schedule no longer names. A disable
/// reaches a timer recorded as off too: the receipt of an enable that took effect may have been lost.
pub async fn set_project_timers(
    state: &AppState,
    id: &str,
    enable: bool,
) -> ApiResult<Vec<ProjectTimer>> {
    let schedules = sdb::for_project_schedule(id).await?;
    let changes = schedules
        .into_iter()
        .filter(|s| s.status == status::ACTIVE)
        .map(|s| set_project_timer(state, id, s, enable));
    // Every admission runs to its end: one that fails must not drop another between its record and its job.
    futures::future::join_all(changes)
        .await
        .into_iter()
        .filter_map(Result::transpose)
        .collect()
}

async fn set_project_timer(
    state: &AppState,
    project_schedule_id: &str,
    s: Schedule,
    enable: bool,
) -> ApiResult<Option<ProjectTimer>> {
    let outcome = |operation_id, skipped| {
        Ok(Some(ProjectTimer {
            schedule_id: s.id.clone(),
            instance_id: s.instance_id,
            operation_id,
            skipped,
        }))
    };
    match admit_project_timer(state, project_schedule_id, &s.id, enable).await {
        Ok(None) => Ok(None),
        Ok(Some(op)) => {
            let id = op.id;
            let job = ops::set_timer(state.clone(), s.id.clone(), enable);
            operations::run(state, op, |_| job);
            outcome(Some(id), None)
        }
        Err(refused) if refused.status().is_client_error() => outcome(None, Some(refused.code)),
        Err(failed) => Err(failed),
    }
}

/// Admits the change of one timer as [`admit_active`] does. `None` when it is no longer this change's to make.
async fn admit_project_timer(
    state: &AppState,
    project_schedule_id: &str,
    id: &str,
    enable: bool,
) -> ApiResult<Option<crate::db::Operation>> {
    if let Some(instance) = find(id).await?.instance_id {
        wait_for_instance(state, instance).await?;
    }
    super::transaction(async || {
        let s = find(id).await?;
        // A later change of the Project schedule sets the timer itself, also when it was admitted first.
        if s.status != status::ACTIVE
            || sdb::project_schedule_enabled(project_schedule_id).await? != Some(enable)
        {
            return Ok(None);
        }
        let node = admit_placement(state, &s, false).await?;
        if enable && let Some(id) = s.instance_id {
            let i = schedule_instance(id).await?;
            require_release(&i)?;
            require_belongs(&s, &i).await?;
        }
        let kind = if enable { ops::ENABLE } else { ops::DISABLE };
        Ok(Some(record_op(&node, kind, &s).await?))
    })
    .await
}

// ---- the runs of a Project schedule ----

/// What a run of a Project schedule by hand did.
#[derive(Debug, Serialize)]
pub struct ProjectRuns {
    /// One run per Instance's Schedule it reached, or the one run of an `operation`, a `task` or a `workflow`: started
    /// now, `queued` for its workflow, `skipped`, or recorded before under the same key.
    pub runs: Vec<ProjectScheduleRun>,
    pub unavailable: Vec<UnavailableTarget>,
}

/// A Schedule that cannot run now. No run is recorded for it, so the same key reaches it later.
#[derive(Debug, Serialize)]
pub struct UnavailableTarget {
    pub schedule_id: String,
    pub instance_id: Option<i64>,
    /// The code [`run`] refuses with, or `schedule.node_unreachable`.
    pub error_code: &'static str,
}

/// Starts one run on each Schedule recorded from `definition`, also while it is disabled: that stops its timers only. An
/// Instance that cannot run it now holds up no other. With `concurrency` `forbid`, a Schedule whose earlier run by hand
/// is still open gets a `skipped` run that links it. A Schedule with a run under `key` starts nothing.
///
/// An `operation`, a `task` or a `workflow` has no Schedules: the Hub starts or queues it itself, once
/// ([`scheduler::run_now`]).
pub async fn run_project_schedule(
    state: &AppState,
    definition: &ProjectSchedule,
    key: Option<&str>,
) -> ApiResult<ProjectRuns> {
    if definition.target_kind != TargetKind::Command {
        return Ok(ProjectRuns {
            runs: vec![scheduler::run_now(state, definition, key).await?],
            unavailable: Vec::new(),
        });
    }
    let mut runs = match key {
        Some(key) => sdb::project_schedule_runs_for_key(&definition.id, key).await?,
        None => Vec::new(),
    };
    let targets: Vec<Schedule> = sdb::for_project_schedule(&definition.id)
        .await?
        .into_iter()
        .filter(|s| {
            !runs
                .iter()
                .any(|run| run.schedule_id.as_ref() == Some(&s.id))
        })
        .collect();
    let admissions = targets
        .iter()
        .map(|s| run_project_target(state, definition, s, key));
    // Every admission runs to its end: one that fails must not drop another between its record and its job.
    let outcomes = futures::future::join_all(admissions).await;
    let mut unavailable = Vec::new();
    for (s, outcome) in targets.iter().zip(outcomes) {
        match outcome {
            Ok(run) => runs.push(run),
            Err(refused) if refused.status().is_client_error() => {
                unavailable.push(UnavailableTarget {
                    schedule_id: s.id.clone(),
                    instance_id: s.instance_id,
                    error_code: refused.code,
                });
            }
            Err(failed) => return Err(failed),
        }
    }
    Ok(ProjectRuns { runs, unavailable })
}

async fn run_project_target(
    state: &AppState,
    definition: &ProjectSchedule,
    s: &Schedule,
    key: Option<&str>,
) -> ApiResult<ProjectScheduleRun> {
    // An open run by hand holds the Instance. When it forbids another, waiting for it would only start that one late.
    let open = open_run(definition, &s.id).await?;
    if open.is_none()
        && let Some(id) = s.instance_id
    {
        wait_for_instance(state, id).await?;
    }
    let (run, op) =
        super::transaction(async || admit_project_run(state, definition, &s.id, key).await).await?;
    if let Some(op) = op {
        let job = ops::run(state.clone(), s.id.clone());
        operations::run(state, op, |_| job);
    }
    Ok(run)
}

/// The run that keeps `definition` from starting another on Schedule `id`.
async fn open_run(definition: &ProjectSchedule, id: &str) -> ApiResult<Option<ProjectScheduleRun>> {
    Ok(match definition.concurrency {
        Concurrency::Forbid => sdb::open_manual_run(id).await?,
        Concurrency::Allow => None,
    })
}

/// Records the run and its Operation together, or a `skipped` run without one. Answers the recorded run when a request
/// with the same key came first.
async fn admit_project_run(
    state: &AppState,
    definition: &ProjectSchedule,
    id: &str,
    key: Option<&str>,
) -> ApiResult<(ProjectScheduleRun, Option<crate::db::Operation>)> {
    if let Some(key) = key
        && let Some(run) = sdb::project_schedule_runs_for_key(&definition.id, key)
            .await?
            .into_iter()
            .find(|run| run.schedule_id.as_deref() == Some(id))
    {
        return Ok((run, None));
    }
    let s = find(id).await?;
    if s.status != status::ACTIVE {
        return Err(state_invalid(
            "The Schedule cannot run in its current state.",
        ));
    }
    let now = Utc::now();
    let mut run = ProjectScheduleRun {
        id: uuid::Uuid::new_v4().to_string(),
        project_schedule_id: definition.id.clone(),
        trigger: RunTrigger::Manual,
        scheduled_for: None,
        idempotency_key: key.map(str::to_owned),
        status: run_status::SKIPPED.into(),
        summary: None,
        error: None,
        error_code: None,
        schedule_id: Some(s.id.clone()),
        operation_id: None,
        task_id: None,
        workflow_run_id: None,
        created_at: now,
        started_at: None,
        finished_at: None,
        workflow: None,
    };
    let op = if let Some(open) = open_run(definition, id).await? {
        run.operation_id = open.operation_id;
        run.summary = Some("An earlier run by hand has not ended.".into());
        run.error_code = Some(RUN_ACTIVE.into());
        run.finished_at = Some(now);
        None
    } else {
        let node = admit_placement(state, &s, false).await?;
        if let Some(instance) = s.instance_id {
            let i = schedule_instance(instance).await?;
            require_release(&i)?;
            require_named(definition, &s, &i)?;
        }
        // The Operation would only fail, and its run would use up the key. `schedule:run` records that Operation.
        if !state.presence.is_online(&node) {
            return Err(ApiError::conflict(
                "schedule.node_unreachable",
                format!("node {node} is offline"),
            ));
        }
        let op = record_op(&node, ops::RUN, &s).await?;
        run.operation_id = Some(op.id.to_string());
        run.status = op.status.as_str().into();
        run.started_at = (op.status == crate::db::Status::Running).then_some(op.created_at);
        Some(op)
    };
    if !sdb::insert_project_schedule_run(&run).await? {
        return Err(laravel::Error::msg("the run is already recorded").into());
    }
    Ok((run, op))
}

/// `definition` still names the environment of `i`, and `s` is still its Schedule.
fn require_named(
    definition: &ProjectSchedule,
    s: &Schedule,
    i: &crate::db::instances::Instance,
) -> ApiResult<()> {
    let environment = ops::environment(i);
    if s.project_schedule_id.as_ref() == Some(&definition.id)
        && definition.environments.iter().any(|e| e == environment)
    {
        return Ok(());
    }
    Err(ApiError::conflict(
        "schedule.project_schedule_inactive",
        format!(
            "the Project schedule of {} does not name {environment}",
            s.id
        ),
    ))
}

/// Starts schedule.destroy. The Schedule is `removing` until the node has removed its files.
async fn destroy(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let held = find(&id).await?;
    if held.status == status::REMOVING {
        return Err(busy(&held));
    }
    if let Some(id) = held.instance_id {
        wait_for_instance(&state, id).await?;
    }
    let (s, op) = super::transaction(async || {
        let s = find(&id).await?;
        if s.status == status::REMOVING {
            return Err(busy(&s));
        }
        let node = admit_placement(&state, &s, true).await?;
        sdb::set_state(&s.id, status::REMOVING, None, Utc::now()).await?;
        let op = record_op(&node, ops::DESTROY, &s).await?;
        Ok((s, op))
    })
    .await?;
    spawn_op(&state, ops::DESTROY, &s, op)
}

// ---- logs ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LogsQuery {
    lines: Option<u32>,
}

/// The newest journal entries of the Schedule's service, newest first, with the Instance's `.env` values and the
/// command redacted.
async fn logs(
    state: Inject<AppState>,
    Path(id): Path<String>,
    query: Result<Query<LogsQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let lines = q.lines.unwrap_or(DEFAULT_LOG_LINES);
    if !(1..=MAX_LOG_LINES).contains(&lines) {
        return Err(ApiError::validation("lines", "must be between 1 and 1000"));
    }
    let s = find(&id).await?;
    if s.status != status::ACTIVE {
        return Err(state_invalid(
            "The Schedule logs are unavailable in its current state.",
        ));
    }
    let (node, instance_id, production, mut values) = if let Some(id) = s.instance_id {
        let i = schedule_instance(id).await?;
        require_awake(&i)?;
        require_release(&i)?;
        let production = i.is_production();
        (
            i.effective_worker_node().to_owned(),
            Some(id.unsigned_abs()),
            production,
            redact::values([&i.environment]),
        )
    } else {
        let node = s
            .node
            .clone()
            .ok_or_else(|| invalid("schedule.target_invalid", "Choose a Schedule target."))?;
        (node, None, false, Vec::new())
    };
    super::require_named_node_online(&state, &node, "schedule.node_unreachable").await?;
    values.push(s.command.clone());
    let call = ScheduleLogs {
        instance_id,
        schedule_id: s.id.clone(),
        production,
        lines,
        redact: values,
    };
    let out = operations::call(&state, &node, &call)
        .await
        .map_err(|message| {
            let code = message.split_once(':').map_or("", |(code, _)| code);
            if code == "schedule.target_inactive" {
                return ApiError::conflict("schedule.target_inactive", message);
            }
            if production && code == ops::NOT_INSTALLED {
                return ApiError::conflict(
                    ops::NOT_INSTALLED,
                    "the live release holds no units of this Schedule; enable or run it to install them",
                );
            }
            ApiError::new(StatusCode::BAD_GATEWAY, code_static(code), message)
        })?;
    Ok(data(logs_answer(&s, lines, out, &call.redact)))
}

fn logs_answer(s: &Schedule, lines: u32, out: ScheduleLogsReply, values: &[String]) -> Value {
    let output = redact::log_text(&out.output, values);
    json!({"id": s.id, "name": s.name, "lines": lines, "output": output, "truncated": out.truncated})
}

/// The static code of an agent failure, from Orbit's `ScheduleErrorCode` and the agent's codes.
fn code_static(code: &str) -> &'static str {
    const CODES: &[&str] = &[
        "schedule.invalid",
        "schedule.target_unavailable",
        "schedule.target_inactive",
        "schedule.artifact_conflict",
        "schedule.calendar_invalid",
        "schedule.rollback_failed",
        "schedule.not_found",
        "schedule.run_active",
        "schedule.failed",
    ];
    CODES
        .iter()
        .find(|c| **c == code)
        .copied()
        .unwrap_or("schedule.logs_failed")
}

#[cfg(test)]
#[path = "schedules_tests.rs"]
mod tests;
