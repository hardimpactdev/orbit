//! Process routes: running units on a node, owned by an Instance or by the node itself. An
//! Instance's Process runs in its container as the app account, as Orbit's container Processes
//! do: it names no `user`, its command may start with a program on the container's `PATH`, and
//! without a working directory it runs in the application folder.
//!
//! State changes answer 202 with an Operation; process:list reads only the Gateway's records
//! and process:logs asks the agent directly. Environment values are secrets: answers show them
//! as `[REDACTED]`, Operation inputs leave them out, and logs have them replaced.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit,
    projects::{
        processes::{
            StrictValue, check_mount_paths, has_line_break_or_nul, valid_absolute_path,
            valid_env_name, valid_name,
        },
        rules::Errors,
    },
};
use crate::{
    AppState,
    db::{
        self,
        processes::{self as pdb, NewProcess, Owner, Process},
    },
    operations::{self, kind, processes as jobs},
    redact,
};

const BODY_KEYS: &[&str] = &[
    "target_type",
    "target_id",
    "name",
    "runtime",
    "command",
    "image",
    "working_directory",
    "environment",
    "ports",
    "volumes",
    "restart_policy",
    "required_mount_paths",
    "user",
    "start",
    "tool",
];

const DOCKER_ONLY: &[&str] = &["image", "ports", "volumes"];

/// The most lines one process:logs read returns, and the default.
const MAX_LOG_LINES: u32 = 1000;
const DEFAULT_LOG_LINES: u32 = 100;

pub fn routes(route: &mut Router) {
    route.get("/processes", list);
    route.post("/processes", create);
    route.delete("/processes/{process}", destroy);
    route.post("/processes/{process}/start", start);
    route.post("/processes/{process}/stop", stop);
    route.post("/processes/{process}/restart", restart);
    route.get("/processes/{process}", show);
    route.get("/processes/{process}/logs", logs);
}

/// The Process as the API shows it, with environment values redacted.
fn view(p: Process) -> Value {
    let mut config = p.spec;
    if let Some(Value::Object(env)) = config.get_mut("environment") {
        for v in env.values_mut() {
            *v = json!(redact::REDACTED);
        }
    }
    json!({
        "id": p.id,
        "node": p.node,
        "instance_id": p.instance_id,
        "project_process_id": p.project_process_id,
        "name": p.name,
        "runtime": p.runtime,
        "desired_state": p.desired_state,
        "status": p.status,
        "runtime_status": p.runtime_status,
        "runtime_config": config,
        "created_at": p.created_at,
        "updated_at": p.updated_at,
    })
}

fn process_id(raw: &str) -> ApiResult<i64> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::validation("process: must be a positive integer"))
}

async fn find(id: i64) -> ApiResult<Process> {
    pdb::get_process(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("process {id} not found")))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(data(record(&id).await?))
}

/// The Process as process:show shows it, also for a record event.
pub(crate) async fn record(id: &str) -> ApiResult<Value> {
    let id = id
        .parse::<i64>()
        .map_err(|_| ApiError::not_found(format!("process {id} not found")))?;
    Ok(view(find(id).await?))
}

fn busy() -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        "another Operation already holds this Process",
    )
}

/// Resolves an owner to its node; an unknown owner is 404.
async fn owner_node(owner: &Owner) -> ApiResult<String> {
    match owner {
        Owner::Node(n) => db::get_node(n)
            .await?
            .map(|n| n.name)
            .ok_or_else(|| ApiError::not_found(format!("node {n} not found"))),
        Owner::Instance(i) => pdb::instance_node(*i)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {i} not found"))),
    }
}

/// `target_type` and `target_id`: a node by name, or an Instance by numeric id.
fn parse_owner(
    e: &mut Errors,
    target_type: Option<&Value>,
    target_id: Option<&Value>,
) -> Option<Owner> {
    match target_type.and_then(Value::as_str) {
        Some("node") => match target_id {
            Some(Value::String(n)) if !n.is_empty() => Some(Owner::Node(n.clone())),
            _ => {
                e.add("target_id", "is required: the node name");
                None
            }
        },
        Some("instance") => match target_id.and_then(Value::as_i64).filter(|i| *i > 0) {
            Some(i) => Some(Owner::Instance(i)),
            None => {
                e.add("target_id", "is required: the numeric Instance id");
                None
            }
        },
        _ => {
            e.add("target_type", "is required and must be instance or node");
            None
        }
    }
}

// ---- list ----

#[derive(Deserialize)]
struct ListQuery {
    target_type: Option<String>,
    target_id: Option<String>,
    node: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

/// One owner's Processes with `target_type` and `target_id`; else every Process, on `node` when given.
async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = |cursor: Option<&str>| -> ApiResult<Option<i64>> {
        cursor
            .map(|c| {
                decode_cursor(c)?
                    .parse::<i64>()
                    .map_err(|_| ApiError::validation("invalid cursor"))
            })
            .transpose()
    };
    if q.target_type.is_none() && q.target_id.is_none() {
        let mut rows =
            pdb::list_all(q.node.as_deref(), after(q.cursor.as_deref())?, limit + 1).await?;
        let next = if rows.len() > limit {
            rows.truncate(limit);
            rows.last().map(|p| encode_cursor(&p.id.to_string()))
        } else {
            None
        };
        return Ok(page(rows.into_iter().map(view).collect::<Vec<_>>(), next));
    }
    if q.node.is_some() {
        return Err(ApiError::validation(
            "node filters every Process; leave out target_type and target_id",
        ));
    }
    let mut e = Errors::default();
    let target_id = q.target_id.map(|t| match t.parse::<i64>() {
        Ok(n) if q.target_type.as_deref() == Some("instance") => json!(n),
        _ => json!(t),
    });
    let owner = parse_owner(
        &mut e,
        q.target_type.map(Value::String).as_ref(),
        target_id.as_ref(),
    );
    e.finish()?;
    let owner = owner.expect("validated");
    let after = match q.cursor.as_deref() {
        None => None,
        Some(c) => Some(
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("invalid cursor"))?,
        ),
    };
    owner_node(&owner).await?;
    let mut rows = pdb::list_processes(&owner, after, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|p| encode_cursor(&p.id.to_string()))
    } else {
        None
    };
    Ok(page(rows.into_iter().map(view).collect::<Vec<_>>(), next))
}

// ---- create ----

/// A checked process:create body.
struct CreateBody {
    owner: Owner,
    name: String,
    spec: Map<String, Value>,
    start: bool,
}

fn validate_create(body: Value) -> ApiResult<CreateBody> {
    let Value::Object(body) = body else {
        return Err(ApiError::validation(
            "body: the request body must be a JSON object",
        ));
    };
    if let Some(k) = body.keys().find(|k| !BODY_KEYS.contains(&k.as_str())) {
        return Err(ApiError::validation(format!(
            "{k}: is not a supported member"
        )));
    }
    let mut e = Errors::default();
    let owner = parse_owner(&mut e, body.get("target_type"), body.get("target_id"));
    let name = body.get("name").and_then(Value::as_str);
    if !name.is_some_and(valid_name) {
        e.add(
            "name",
            "is required: 1 to 63 lowercase letters, digits or inner hyphens",
        );
    }
    match body.get("runtime").and_then(Value::as_str) {
        Some("systemd") => {}
        Some("docker") => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.target_unsupported",
                "docker Processes are not built yet; use runtime systemd",
            ));
        }
        _ => e.add("runtime", "is required and must be systemd or docker"),
    }
    for key in DOCKER_ONLY {
        if body.contains_key(*key) {
            e.add(*key, "is allowed only for docker");
        }
    }
    let in_instance = matches!(owner, Some(Owner::Instance(_)));
    match body.get("command").and_then(Value::as_array) {
        Some(c) if (1..=64).contains(&c.len()) => {
            if !c.iter().all(|a| {
                a.as_str()
                    .is_some_and(|a| a.len() <= 4096 && !has_line_break_or_nul(a))
            }) {
                e.add(
                    "command",
                    "each argument must be a string of at most 4096 characters without line breaks",
                );
            }
            // In a container, a bare program name resolves on the container's PATH.
            let first = c[0].as_str().unwrap_or_default();
            if !(first.starts_with('/')
                || (in_instance && !first.is_empty() && !first.contains('/')))
            {
                e.add(
                    "command.0",
                    if in_instance {
                        "the executable must be an absolute path or a program name"
                    } else {
                        "the executable must be an absolute path"
                    },
                );
            }
        }
        _ => e.add("command", "is required: a list of 1 to 64 arguments"),
    }
    if let Some(v) = body.get("working_directory").filter(|v| !v.is_null())
        && !v
            .as_str()
            .is_some_and(|s| s.len() <= 4096 && valid_absolute_path(s))
    {
        e.add(
            "working_directory",
            "must be an absolute path without .. segments, at most 4096 characters",
        );
    }
    if let Some(env) = body.get("environment") {
        match env.as_object() {
            Some(env) if env.len() <= 100 => {
                if !env.keys().all(|k| valid_env_name(k)) {
                    e.add("environment", "contains an invalid variable name");
                }
                if !env.values().all(|v| {
                    v.as_str()
                        .is_some_and(|v| v.len() <= 4096 && !has_line_break_or_nul(v))
                }) {
                    e.add(
                        "environment",
                        "each value must be a string of at most 4096 characters without line breaks",
                    );
                }
            }
            Some(_) => e.add("environment", "must have at most 100 variables"),
            None => e.add("environment", "must be an object"),
        }
    }
    if let Some(p) = body.get("restart_policy").filter(|v| !v.is_null())
        && !p
            .as_str()
            .is_some_and(|p| ["never", "on-failure", "always", "unless-stopped"].contains(&p))
    {
        e.add(
            "restart_policy",
            "must be never, on-failure, always or unless-stopped",
        );
    }
    if let Some(v) = body.get("required_mount_paths") {
        check_mount_paths(&mut e, "required_mount_paths", v);
    }
    if in_instance && body.get("user").is_some_and(|v| !v.is_null()) {
        e.add(
            "user",
            "is not allowed: an Instance's Process runs as the app account",
        );
    } else if let Some(u) = body.get("user").filter(|v| !v.is_null())
        && !u.as_str().is_some_and(valid_user)
    {
        e.add(
            "user",
            "must be an existing non-root account: a lowercase letter or _, then up to 31 lowercase letters, digits, _ or -",
        );
    }
    let start = match body.get("start") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            e.add("start", "must be true or false");
            false
        }
    };
    e.finish()?;
    let spec = jobs::SPEC_KEYS
        .iter()
        .filter_map(|k| {
            body.get(*k)
                .filter(|v| !v.is_null())
                .map(|v| ((*k).to_owned(), v.clone()))
        })
        .collect();
    Ok(CreateBody {
        owner: owner.expect("validated"),
        name: name.expect("validated").to_owned(),
        spec,
        start,
    })
}

/// A system account name, never root. Same rule as the agent's renderer.
fn valid_user(name: &str) -> bool {
    name != "root"
        && name.len() <= 32
        && name
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || *b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

async fn create(
    state: Inject<AppState>,
    body: Result<Json<StrictValue>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(StrictValue(body)) = body?;
    Ok(accepted(create_op(&state, body).await?))
}

/// process:create with a parsed body: checks it, records the Process and starts its Operation.
pub(crate) async fn create_op(state: &AppState, body: Value) -> ApiResult<db::Operation> {
    let tool = body.get("tool").cloned();
    let runtime = body.get("runtime").cloned();
    let mut body = validate_create(body)?;
    let start = body.start;
    // The name check, the Process and its Operation are one transaction.
    let (p, op) = super::transaction(async move || {
        let node = owner_node(&body.owner).await?;
        if let Owner::Instance(i) = body.owner
            && !body.spec.contains_key("working_directory")
        {
            let app = operations::instances::application_of(i)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("instance {i} not found")))?;
            body.spec.insert("working_directory".into(), json!(app));
        }
        if pdb::find_by_name(&body.owner, &body.name).await?.is_some() {
            return Err(ApiError::conflict(
                "process.name_taken",
                "another Process of this owner already uses this name",
            ));
        }
        let (target_type, target_id, instance_id) = match &body.owner {
            Owner::Node(n) => ("node", json!(n), None),
            Owner::Instance(i) => ("instance", json!(i), Some(*i)),
        };
        let p = pdb::insert_process(
            &NewProcess {
                node: node.clone(),
                instance_id,
                project_process_id: None,
                name: body.name,
                runtime: "systemd".into(),
                spec: body.spec,
                desired_state: if body.start {
                    jobs::RUNNING
                } else {
                    jobs::STOPPED
                }
                .into(),
            },
            Utc::now(),
        )
        .await?;
        let tool = super::tools::process_tool(
            &node,
            runtime.as_ref().and_then(Value::as_str).unwrap_or_default(),
            tool.as_ref(),
        )
        .await?;
        crate::db::tools::set_process_tool(p.id, tool).await?;
        let input = json!({
            "process": p.id, "name": p.name, "target_type": target_type,
            "target_id": target_id, "start": body.start,
        });
        let op = operations::record(&node, kind::PROCESS_CREATE, input).await?;
        Ok((p, op))
    })
    .await?;
    operations::run(state, op.clone(), move |s| jobs::create(s, p.id, start));
    Ok(op)
}

// ---- start, stop, restart, destroy ----

/// Checks the Process is free and records its Operation under one lock.
async fn begin(
    raw: &str,
    kind: &str,
    check: impl FnOnce(&Process) -> ApiResult<()>,
) -> ApiResult<(Process, db::Operation)> {
    crate::api::transaction(async move || {
        let id = process_id(raw)?;
        let p = find(id).await?;
        check(&p)?;
        if pdb::process_busy(id).await? {
            return Err(busy());
        }
        let op =
            operations::record(&p.node, kind, json!({"process": p.id, "name": p.name})).await?;
        Ok((p, op))
    })
    .await
}

async fn control(
    state: Inject<AppState>,
    raw: String,
    kind: &'static str,
    agent: &'static str,
) -> ApiResult<Response> {
    let (p, op) = begin(&raw, kind, |_| Ok(())).await?;
    operations::run(&state, op.clone(), move |s| jobs::control(s, p.id, agent));
    Ok(accepted(op))
}

async fn start(state: Inject<AppState>, Path(raw): Path<String>) -> ApiResult<Response> {
    control(state, raw, kind::PROCESS_START, action::PROCESS_START).await
}

async fn stop(state: Inject<AppState>, Path(raw): Path<String>) -> ApiResult<Response> {
    control(state, raw, kind::PROCESS_STOP, action::PROCESS_STOP).await
}

async fn restart(state: Inject<AppState>, Path(raw): Path<String>) -> ApiResult<Response> {
    control(state, raw, kind::PROCESS_RESTART, action::PROCESS_RESTART).await
}

/// The optional body `{"instance_id": n}`, which an Instance's Process must send to confirm
/// its owner.
async fn destroy(
    state: Inject<AppState>,
    Path(raw): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let confirm =
        if body.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            let v: Value = serde_json::from_slice(&body)
                .map_err(|e| ApiError::validation(format!("body: {e}")))?;
            let Value::Object(mut v) = v else {
                return Err(ApiError::validation("body: must be a JSON object"));
            };
            if v.keys().any(|k| k != "instance_id") {
                return Err(ApiError::validation("body: only instance_id is supported"));
            }
            match v.remove("instance_id") {
                None | Some(Value::Null) => None,
                Some(i) => Some(i.as_i64().filter(|i| *i > 0).ok_or_else(|| {
                    ApiError::validation("instance_id: must be a positive integer")
                })?),
            }
        };
    Ok(accepted(destroy_op(&state, &raw, confirm).await?))
}

/// process:destroy: `confirm` is the Instance id an Instance's Process must name.
pub(crate) async fn destroy_op(
    state: &AppState,
    raw: &str,
    confirm: Option<i64>,
) -> ApiResult<db::Operation> {
    let (p, op) = begin(raw, kind::PROCESS_DESTROY, |p| {
        match (p.instance_id, confirm) {
            (Some(_), None) => Err(ApiError::validation(
                "instance_id: is required to destroy an Instance's Process",
            )),
            (Some(owner), Some(given)) if owner != given => Err(ApiError::conflict(
                "process.instance_mismatch",
                format!("process {} belongs to instance {owner}", p.id),
            )),
            (None, Some(_)) => Err(ApiError::conflict(
                "process.instance_mismatch",
                format!("process {} belongs to node {}", p.id, p.node),
            )),
            _ => Ok(()),
        }
    })
    .await?;
    operations::run(state, op.clone(), move |s| jobs::destroy(s, p.id));
    Ok(op)
}

// ---- logs ----

#[derive(Deserialize)]
struct LogsQuery {
    lines: Option<u32>,
}

/// The unit's newest journal entries, newest first, with the Process's environment values
/// redacted. Starts no Operation.
async fn logs(
    state: Inject<AppState>,
    Path(raw): Path<String>,
    query: Result<Query<LogsQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let lines = q.lines.unwrap_or(DEFAULT_LOG_LINES);
    if !(1..=MAX_LOG_LINES).contains(&lines) {
        return Err(ApiError::validation("lines: must be between 1 and 1000"));
    }
    let id = process_id(&raw)?;
    let p = find(id).await?;
    let unavailable =
        |m: String| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "node.unavailable", m);
    operations::require_online(&state, &p.node)
        .await
        .map_err(unavailable)?;
    let out = operations::send_action(&state, &p.node, action::PROCESS_LOGS, {
        let mut params = jobs::target(&p);
        params["lines"] = json!(lines);
        params
    })
    .await
    .map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, "process.logs_failed", m))?;
    let values = redact::values(p.spec.get("environment").and_then(Value::as_object));
    let text = redact::redact(out["output"].as_str().unwrap_or_default(), &values);
    Ok(data(
        json!({"id": p.id, "name": p.name, "lines": lines, "logs": text}),
    ))
}

#[cfg(test)]
#[path = "processes_tests.rs"]
mod tests;
