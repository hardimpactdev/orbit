//! Schedule routes: one shell command on a systemd calendar in an Instance's container.
//!
//! Fields, rules and codes follow Orbit's Laravel Gateway (`StoreScheduleRequest`, `ScheduleSpecificationValidator`,
//! `ScheduleErrorCode`, `CreateScheduleAction`, `ActivateScheduleAction`, `RunScheduleAction`, `DestroyScheduleAction`,
//! `ShowScheduleLogsAction`, `ScheduleData`). Omega runs Schedules only in Instances, only as systemd timers, and has no
//! run records yet. The command is a secret: it is stored encrypted, shown only by `schedule:show`, and never in an
//! Operation, a list or a log.

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_proto::action;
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

pub fn routes(route: &mut super::Api<'_>) {
    route.get("schedule:list", "/schedules", list);
    route.post("schedule:create", "/schedules", create);
    route.get("schedule:show", "/schedules/{schedule}", show);
    route.http_only("schedule:show");
    route.delete("schedule:destroy", "/schedules/{schedule}", destroy);
    route.post(
        "schedule:activate",
        "/schedules/{schedule}/activate",
        activate,
    );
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
        "target_type": INSTANCE,
        "target_id": s.instance_id,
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
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Schedules ordered by name, then id, without their commands.
async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    if q.target_type.as_deref().is_some_and(|t| t != INSTANCE) {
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

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(data(view(&find(&id).await?, true)))
}

// ---- create ----

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    target_type: String,
    target_id: i64,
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
    if b.target_type != INSTANCE {
        return Err(invalid(
            "schedule.target_invalid",
            "The Schedule target is invalid: Schedules run in an Instance.",
        ));
    }
    if b.target_id < 1 {
        return Err(invalid(
            "schedule.target_invalid",
            "The Schedule target is invalid.",
        ));
    }
    let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    check_spec(&b.name, &b.calendar, &b.command, timeout).map_err(|(c, m)| invalid(c, m))?;
    wait_for_instance(&state, b.target_id).await?;
    let (s, op) = super::transaction(async || {
        let i = idb::get(b.target_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {} not found", b.target_id)))?;
        require_active(&i)?;
        release_free(&i).await?;
        let now = Utc::now();
        let s = match sdb::by_name(i.id, &b.name).await? {
            Some(s) => {
                let same = s.calendar == b.calendar
                    && s.command == b.command
                    && s.timeout_seconds == timeout;
                if !same {
                    return Err(ApiError::conflict(
                        "schedule.retry_conflict",
                        "A Schedule with this target and name has a different specification.",
                    ));
                }
                if s.status == status::REMOVING {
                    return Err(state_invalid("The Schedule is being removed."));
                }
                if sdb::busy(&s.id).await? {
                    return Err(busy(&s));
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
                instance_id: i.id,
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
        let op = record_op(&i.node, ops::CREATE, &s).await?;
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

/// A change of a Schedule (create, activate, disable, run) needs an `active`, awake Instance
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
    if sdb::busy(&held.id).await? {
        return Err(busy(&held));
    }
    wait_for_instance(state, held.instance_id).await?;
    super::transaction(async || {
        let s = find(id).await?;
        if s.status != status::ACTIVE {
            return Err(state_invalid(refusal));
        }
        if sdb::busy(&s.id).await? {
            return Err(busy(&s));
        }
        let i = idb::get(s.instance_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {} not found", s.instance_id)))?;
        require_active(&i)?;
        release_free(&i).await?;
        let op = record_op(&i.node, kind, &s).await?;
        Ok((s, op))
    })
    .await
}

async fn activate(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, op) = admit_active(
        &state,
        &id,
        ops::ENABLE,
        "The Schedule cannot be activated in its current state.",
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
    if held.status == status::REMOVING || sdb::busy(&held.id).await? {
        return Err(busy(&held));
    }
    wait_for_instance(&state, held.instance_id).await?;
    let (s, op) = super::transaction(async || {
        let s = find(&id).await?;
        if s.status == status::REMOVING || sdb::busy(&s.id).await? {
            return Err(busy(&s));
        }
        let i = idb::get(s.instance_id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {} not found", s.instance_id)))?;
        require_awake(&i)?;
        release_free(&i).await?;
        sdb::set_state(&s.id, status::REMOVING, None, Utc::now()).await?;
        let op = record_op(&i.node, ops::DESTROY, &s).await?;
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
    let i = idb::get(s.instance_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("instance {} not found", s.instance_id)))?;
    require_awake(&i)?;
    let params = json!({"instance_id": i.id, "schedule_id": s.id, "lines": lines});
    let params = ops::placed(&i, params).ok_or_else(|| {
        ApiError::conflict(
            "schedule.target_unavailable",
            format!("production Instance {} has no live release yet", i.id),
        )
    })?;
    super::require_named_node_online(&state, &i.node, "schedule.node_unreachable").await?;
    let out = operations::send_action(&state, &i.node, action::SCHEDULE_LOGS, params)
        .await
        .map_err(|m| {
            let (_, code) = ops::failure(&m, "logs", "schedule.logs_failed");
            if code == "schedule.target_inactive" {
                return ApiError::conflict("schedule.target_inactive", m.to_string());
            }
            ApiError::new(StatusCode::BAD_GATEWAY, code_static(code), m.to_string())
        })?;
    Ok(data(logs_answer(&s, &i.environment, lines, &out)?))
}

/// The logs answer from the agent's `{unit, output, truncated}`: the output with the Instance's `.env` values and the
/// command redacted, and Orbit's `truncated`.
fn logs_answer(
    s: &Schedule,
    environment: &serde_json::Map<String, Value>,
    lines: u32,
    out: &Value,
) -> ApiResult<Value> {
    let (Some(output), Some(truncated)) = (out["output"].as_str(), out["truncated"].as_bool())
    else {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "schedule.logs_failed",
            "the node answered without output and truncated",
        ));
    };
    let mut values = redact::values([environment]);
    values.push(s.command.clone());
    let output = redact::log_text(output, &values);
    Ok(
        json!({"id": s.id, "name": s.name, "lines": lines, "output": output, "truncated": truncated}),
    )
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
