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
use laravel::{container::Inject, routing::Router};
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
const NODE: &str = "node";

pub fn routes(route: &mut Router) {
    route.get("/schedules", list);
    route.post("/schedules", create);
    route.get("/schedules/{schedule}", show);
    route.delete("/schedules/{schedule}", destroy);
    route.post("/schedules/{schedule}/activate", activate);
    route.post("/schedules/{schedule}/disable", disable);
    route.post("/schedules/{schedule}/run", run);
    route.get("/schedules/{schedule}/logs", logs);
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

/// Converts a 5-field cron expression (`min hour dom month dow`) into a systemd `OnCalendar` string when possible.
/// Used by in-place adoption so existing Orbit cron schedules become systemd timers.
pub fn cron_to_systemd(calendar: &str) -> Option<String> {
    let fields: Vec<&str> = calendar.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    let [min, hour, dom, month, dow] = [fields[0], fields[1], fields[2], fields[3], fields[4]];
    let conv_part = |s: &str, max: u32, pad: bool| -> Option<String> {
        if s == "*" {
            return Some("*".into());
        }
        if let Some(step) = s.strip_prefix("*/") {
            let n: u32 = step.parse().ok()?;
            if n == 0 || n > max {
                return None;
            }
            return Some(format!("0/{n}"));
        }
        let n: u32 = s.parse().ok()?;
        if n > max {
            return None;
        }
        Some(if pad {
            format!("{n:02}")
        } else {
            n.to_string()
        })
    };
    let m = conv_part(min, 59, true)?;
    let h = conv_part(hour, 23, true)?;
    let d = conv_part(dom, 31, true)?;
    let mo = conv_part(month, 12, true)?;
    let prefix = if dow == "*" {
        String::new()
    } else {
        let day = match dow {
            "0" | "7" => "Sun",
            "1" => "Mon",
            "2" => "Tue",
            "3" => "Wed",
            "4" => "Thu",
            "5" => "Fri",
            "6" => "Sat",
            _ => return None,
        };
        format!("{day} ")
    };
    Some(format!("{prefix}*-{mo}-{d} {h}:{m}:00"))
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
pub(crate) fn view(s: &Schedule, with_command: bool) -> Value {
    let (target_type, target_id) = match (s.instance_id, &s.node) {
        (Some(iid), _) => (INSTANCE, json!(iid)),
        (None, Some(node)) => (NODE, json!(node)),
        (None, None) => (INSTANCE, Value::Null),
    };
    let mut v = json!({
        "id": s.id,
        "target_type": target_type,
        "target_id": target_id,
        "project_schedule_id": s.project_schedule_id,
        "name": s.name,
        "calendar": s.calendar,
        "timeout_seconds": s.timeout_seconds,
        "desired_timer_state": s.desired_timer_state,
        "status": s.status,
        "failed_step": s.failed_step,
        "error_code": s.error_code,
        "working_directory": s.working_directory,
        "user": s.user,
        "replaced_timer": s.replaced_timer,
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
    target_id: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Schedules ordered by name, then id, without their commands.
async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let (instance_id, node) = match (q.target_type.as_deref(), q.target_id.as_deref()) {
        (None, None) => (None, None),
        (None | Some(INSTANCE), Some(raw)) => {
            let id = raw
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .ok_or_else(|| {
                    invalid("schedule.target_invalid", "The Schedule target is invalid.")
                })?;
            (Some(id), None)
        }
        (Some(INSTANCE), None) => (None, None),
        (Some(NODE), Some(name)) if !name.is_empty() => (None, Some(name.to_owned())),
        (Some(NODE), None) => (None, None),
        _ => {
            return Err(invalid(
                "schedule.target_invalid",
                "The Schedule target is invalid.",
            ));
        }
    };
    let after = match q.cursor.as_deref().map(decode_cursor).transpose()? {
        None => None,
        Some(c) => Some(
            c.split_once('\n')
                .map(|(n, i)| (n.to_owned(), i.to_owned()))
                .ok_or_else(|| ApiError::validation("invalid cursor"))?,
        ),
    };
    let filter = sdb::Filter {
        instance_id,
        node,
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
    target_id: Value,
    name: String,
    calendar: String,
    command: String,
    timeout_seconds: Option<i64>,
    start: Option<bool>,
    working_directory: Option<String>,
    user: Option<String>,
}

enum TargetOwner {
    Instance(i64),
    Node(String),
}

async fn schedule_node(s: &Schedule) -> ApiResult<String> {
    if let Some(iid) = s.instance_id {
        let i = idb::get(iid)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {iid} not found")))?;
        Ok(i.node)
    } else if let Some(node) = &s.node {
        crate::db::get_node(node)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
        Ok(node.clone())
    } else {
        Err(ApiError::not_found(format!(
            "schedule {} has no target",
            s.id
        )))
    }
}

/// Starts schedule.create. Sending the same Schedule again (same target, name and values) starts its install again;
/// other values under a taken name refuse `schedule.retry_conflict`, as in Orbit.
async fn create(
    state: Inject<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body?;
    let owner = match b.target_type.as_str() {
        INSTANCE => match b.target_id.as_i64().filter(|id| *id >= 1) {
            Some(id) => TargetOwner::Instance(id),
            None => {
                return Err(invalid(
                    "schedule.target_invalid",
                    "The Schedule target is invalid.",
                ));
            }
        },
        NODE => match b.target_id.as_str().filter(|n| !n.is_empty()) {
            Some(n) => TargetOwner::Node(n.to_owned()),
            None => {
                return Err(invalid(
                    "schedule.target_invalid",
                    "The Schedule target is invalid: a node target takes the node name.",
                ));
            }
        },
        _ => {
            return Err(invalid(
                "schedule.target_invalid",
                "The Schedule target is invalid: use instance or node.",
            ));
        }
    };
    let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    check_spec(&b.name, &b.calendar, &b.command, timeout).map_err(|(c, m)| invalid(c, m))?;
    let (s, node) = super::transaction(async || {
        let (instance_id, owner_node, node, existing) = match &owner {
            TargetOwner::Instance(iid) => {
                let i = idb::get(*iid)
                    .await?
                    .ok_or_else(|| ApiError::not_found(format!("instance {iid} not found")))?;
                if i.status != instance_status::ACTIVE {
                    return Err(ApiError::conflict(
                        "schedule.target_unavailable",
                        format!("instance {} is {}", i.id, i.status),
                    ));
                }
                let ex = sdb::by_name(i.id, &b.name).await?;
                (Some(i.id), None, i.node, ex)
            }
            TargetOwner::Node(n) => {
                crate::db::get_node(n)
                    .await?
                    .ok_or_else(|| ApiError::not_found(format!("node {n} not found")))?;
                let ex = sdb::by_node_name(n, &b.name).await?;
                (None, Some(n.clone()), n.clone(), ex)
            }
        };
        let now = Utc::now();
        let s = match existing {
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
                instance_id,
                node: owner_node,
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
                working_directory: b.working_directory.clone(),
                user: b.user.clone(),
                replaced_timer: None,
                last_run: Default::default(),
                created_at: now,
                updated_at: now,
            },
        };
        sdb::save(&s).await?;
        Ok((s, node))
    })
    .await?;
    start(&state, &node, ops::CREATE, &s).await
}

/// Records and starts the Schedule Operation `kind`. Its input names the Schedule only, never the command.
async fn start(state: &AppState, node: &str, kind: &str, s: &Schedule) -> ApiResult<Response> {
    let input = match (s.instance_id, &s.node) {
        (Some(iid), _) => json!({"schedule_id": s.id, "instance_id": iid}),
        (None, Some(n)) => json!({"schedule_id": s.id, "node": n}),
        (None, None) => json!({"schedule_id": s.id}),
    };
    let op = operations::record(node, kind, input).await?;
    let job = ops::job(state.clone(), kind, s.id.clone()).expect("a Schedule Operation kind");
    operations::run(state, op.clone(), |_| job);
    Ok(accepted(op))
}

/// Admits a change of an `active` Schedule that no other Operation holds; answers it and its host node.
async fn admit_active(id: &str, refusal: &str) -> ApiResult<(Schedule, String)> {
    super::transaction(async || {
        let s = find(id).await?;
        if s.status != status::ACTIVE {
            return Err(state_invalid(refusal));
        }
        if sdb::busy(&s.id).await? {
            return Err(busy(&s));
        }
        let node = schedule_node(&s).await?;
        Ok((s, node))
    })
    .await
}

async fn activate(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, node) = admit_active(
        &id,
        "The Schedule cannot be activated in its current state.",
    )
    .await?;
    start(&state, &node, ops::ENABLE, &s).await
}

async fn disable(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, node) = admit_active(&id, "Only an active Schedule can be disabled.").await?;
    start(&state, &node, ops::DISABLE, &s).await
}

async fn run(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, node) = admit_active(&id, "The Schedule cannot run in its current state.").await?;
    start(&state, &node, ops::RUN, &s).await
}

/// Starts schedule.destroy. The Schedule is `removing` until the node has removed its files.
async fn destroy(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let (s, node) = super::transaction(async || {
        let s = find(&id).await?;
        if s.status == status::REMOVING || sdb::busy(&s.id).await? {
            return Err(busy(&s));
        }
        let node = schedule_node(&s).await?;
        sdb::set_state(&s.id, status::REMOVING, None, Utc::now()).await?;
        Ok((s, node))
    })
    .await?;
    start(&state, &node, ops::DESTROY, &s).await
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
        return Err(ApiError::validation("lines: must be between 1 and 1000"));
    }
    let s = find(&id).await?;
    if s.status != status::ACTIVE {
        return Err(state_invalid(
            "The Schedule logs are unavailable in its current state.",
        ));
    }
    let (node, env, params) = if let Some(iid) = s.instance_id {
        let i = idb::get(iid)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {iid} not found")))?;
        let params = json!({"instance_id": i.id, "schedule_id": s.id, "lines": lines});
        (i.node, i.environment, params)
    } else {
        let node = schedule_node(&s).await?;
        let params = json!({"schedule_id": s.id, "lines": lines});
        (node, serde_json::Map::new(), params)
    };
    operations::require_online(&state, &node)
        .await
        .map_err(|m| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "schedule.node_unreachable",
                m,
            )
        })?;
    let out = operations::send_action(&state, &node, action::SCHEDULE_LOGS, params)
        .await
        .map_err(|m| {
            let (_, code) = ops::failure(&m, "logs", "schedule.logs_failed");
            ApiError::new(StatusCode::BAD_GATEWAY, code_static(code), m)
        })?;
    Ok(data(logs_answer(&s, &env, lines, &out)?))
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
    let mut values = redact::values(Some(environment));
    values.push(s.command.clone());
    let output = redact::redact(output, &values);
    Ok(
        json!({"id": s.id, "name": s.name, "lines": lines, "output": output, "truncated": truncated}),
    )
}

/// The static code of an agent failure, from Orbit's `ScheduleErrorCode` and the agent's codes.
fn code_static(code: &str) -> &'static str {
    const CODES: &[&str] = &[
        "schedule.invalid",
        "schedule.target_unavailable",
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
