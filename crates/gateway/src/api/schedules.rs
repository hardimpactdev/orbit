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
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{
        instances::{self as idb, status as instance_status},
        schedules::{self as sdb, Schedule, desired, status},
    },
    operations::{self, schedules as ops},
    redact,
};

pub const DEFAULT_TIMEOUT: i64 = 3600;
pub const MAX_TIMEOUT: i64 = 86_400;
pub const MAX_COMMAND_BYTES: usize = 4096;
pub const DEFAULT_LOG_LINES: u32 = 100;
pub const MAX_LOG_LINES: u32 = 1000;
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

/// A Schedule name: lowercase letters and digits in hyphen-joined parts, at most 63.
pub fn valid_name(n: &str) -> bool {
    n.len() <= 63
        && !n.is_empty()
        && n.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// A cron expression: five or more space-separated fields of cron characters. systemd takes none, and Omega fires
/// Schedules only from systemd timers.
fn looks_like_cron(calendar: &str) -> bool {
    let fields: Vec<&str> = calendar.split_whitespace().collect();
    (5..=7).contains(&fields.len())
        && fields.iter().all(|f| {
            f.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"*/,-?#".contains(&b))
        })
}

/// Orbit's `ScheduleSpecificationValidator`, plus the refusal of cron expressions. Answers the code and message of the
/// first broken rule.
pub fn check_spec(
    name: &str,
    calendar: &str,
    command: &str,
    timeout_seconds: i64,
) -> Result<(), (&'static str, &'static str)> {
    if !valid_name(name) {
        return Err(("schedule.name_invalid", "The Schedule name is invalid."));
    }
    if calendar.is_empty()
        || calendar.len() > 255
        || !calendar.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err((
            "schedule.calendar_invalid",
            "The Schedule calendar is invalid.",
        ));
    }
    if looks_like_cron(calendar) {
        return Err((
            "schedule.calendar_invalid",
            "The Schedule calendar is a cron expression; use a systemd calendar such as minutely or *:0/5.",
        ));
    }
    if command.is_empty()
        || command.len() > MAX_COMMAND_BYTES
        || command.contains(['\0', '\r', '\n'])
    {
        return Err((
            "schedule.command_invalid",
            "The Schedule command is invalid.",
        ));
    }
    if !(1..=MAX_TIMEOUT).contains(&timeout_seconds) {
        return Err((
            "schedule.timeout_invalid",
            "The Schedule timeout is invalid.",
        ));
    }
    Ok(())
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

async fn show(Path(id): Path<String>, tool: Option<Extension<crate::mcp::ToolCall>>) -> ApiResult {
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
            let serving = super::nodes::find_node(node).await?;
            super::nodes::check_managed_node_eligible(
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
            (i.node, sdb::by_name(id, &b.name).await?)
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
        Ok(i.node)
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
        if i.is_production() && i.release_live.is_none() {
            return Err(ApiError::conflict(
                "schedule.target_unavailable",
                format!("production Instance {} has no live release yet", i.id),
            ));
        }
        let production = i.is_production();
        (
            i.node,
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
