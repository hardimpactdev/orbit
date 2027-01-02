//! Process routes: running units on a node, owned by an Instance or by the node itself. An
//! Instance's Process runs in its container as the app account, as Orbit's container Processes
//! do: it names no `user`, its command may start with a program on the container's `PATH`,
//! without a working directory it runs in the application folder, and it reads the
//! application's `.env`.
//!
//! State changes answer 202 with an Operation; process:list reads only the Hub's records
//! and process:logs asks the agent directly. Environment values are secrets: answers show them
//! as `[REDACTED]`, Operation inputs leave them out, and logs have them replaced.

use axum::{
    Extension,
    body::Bytes,
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub use crate::validation::process::check_health_check;

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::validation::{
    Errors,
    process::{
        CANONICAL_PATH, StrictValue, check_mount_paths, has_line_break_or_nul, valid_env_name,
        valid_name,
    },
};
use crate::{
    AppState, access,
    db::{
        self,
        processes::{self as pdb, NewProcess, Owner, Process},
    },
    operations::{self, kind, processes as jobs},
    redact,
};
use orbit_hub_core::process_states;

#[path = "processes_docker.rs"]
pub mod docker;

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
    "egress",
    "restart_policy",
    "restart_on_deploy",
    "required_mount_paths",
    "user",
    "start",
    "tool",
    "health_check",
];

const DOCKER_ONLY: &[&str] = &["image", "ports", "volumes", "egress"];

/// The most lines one process:logs read returns, and the default.
const MAX_LOG_LINES: u32 = 1000;
const DEFAULT_LOG_LINES: u32 = 100;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("process:list", "/processes", list);
    route.post("process:create", "/processes", create);
    route.patch("process:update", "/processes/{process}", update);
    route.delete("process:destroy", "/processes/{process}", destroy);
    route.post("process:start", "/processes/{process}/start", start);
    route.post("process:stop", "/processes/{process}/stop", stop);
    route.post("process:restart", "/processes/{process}/restart", restart);
    route.get("process:show", "/processes/{process}", show);
    route.get("process:logs", "/processes/{process}/logs", logs);
}

/// The Processes as the API shows them, with what their nodes see of them now.
async fn views(state: &AppState, processes: Vec<Process>) -> ApiResult<Vec<Value>> {
    let ids: Vec<i64> = processes.iter().map(|p| p.id).collect();
    let asleep = pdb::asleep(&ids).await?;
    let now = Utc::now();
    let one = |p: Process| {
        let observed = process_states::view(state, &p, asleep.contains(&p.id), now);
        let mut shown = view(p);
        shown["observed"] = json!(observed);
        shown
    };
    Ok(processes.into_iter().map(one).collect())
}

/// The Process as recorded, with environment values redacted.
fn view(p: Process) -> Value {
    let mut config = p.spec;
    config.remove(RETIRED);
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
        .ok_or_else(|| ApiError::validation("process", "must be a positive integer"))
}

async fn find(id: i64) -> ApiResult<Process> {
    pdb::get_process(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("process {id} not found")))
}

async fn show(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult {
    let id = id
        .parse::<i64>()
        .map_err(|_| ApiError::not_found(format!("process {id} not found")))?;
    let mut shown = views(&state, vec![find(id).await?]).await?;
    Ok(data(shown.remove(0)))
}

fn busy() -> ApiError {
    ApiError::conflict(
        "operation.target_busy",
        "another Operation already holds this Process",
    )
}

/// Orbit's answer when another change of the Instance held it for the whole wait.
pub fn operation_busy() -> ApiError {
    ApiError::conflict(
        "process.operation_busy",
        "Another Process operation is active for this Instance. Retry the request.",
    )
}

/// Orbit's Process admission lock: a change of an Instance's Process waits up to 30 s while the Instance's create,
/// deploy or another lifecycle change, or a change of another of its Processes, runs; then answers
/// `process.operation_busy`. Inside the transaction that records the Operation, [`instance_free`] checks again.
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
        Err(operation_busy())
    }
}

/// No other Operation holds the Instance: checked in the transaction that records a change of its Process.
async fn instance_free(instance_id: i64) -> ApiResult<()> {
    let kinds = operations::instances::busy_kinds();
    if crate::operations::instances::busy(instance_id, &kinds).await {
        return Err(operation_busy());
    }
    Ok(())
}

/// How strictly a Process action checks its Instance, after Orbit's `ProcessTargetResolver`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetUse {
    /// create, update, start, stop and restart (`forAdmission`): the Instance must be `active`
    /// and awake.
    Admission,
    /// logs (`forInspection`) and destroy (`forRemoval`): any lifecycle status, so a `failed`
    /// Instance can still show and remove its Processes; the container must still be awake.
    Inspection,
}

/// Checks that Instance `id` can take a Process action of `use_`. A sleeping (frozen) development
/// Instance always refuses, and for [`TargetUse::Admission`] an Instance not in `active` status
/// refuses too, both with `409 process.target_inactive`.
async fn require_target_instance(id: i64, use_: TargetUse) -> ApiResult<()> {
    let instance = db::instances::target_state(id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?;
    if use_ == TargetUse::Admission && instance.status != db::instances::status::ACTIVE {
        return Err(ApiError::conflict(
            "process.target_inactive",
            format!("instance {id} is {}, not active", instance.status),
        ));
    }
    if !instance.is_production() && instance.power != db::instances::power::AWAKE {
        return Err(ApiError::conflict(
            "process.target_inactive",
            format!("instance {id} is asleep; wake it before running Process actions"),
        ));
    }
    Ok(())
}

/// `422 process.platform_unsupported` unless `node` runs Linux (Orbit's
/// `ProcessTargetResolver::ensureLinux`). An Instance's node always runs Linux, so only node targets check it.
async fn require_linux_node(node: &str) -> ApiResult<()> {
    let n = db::get_node(node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    super::require_linux(&n, "process.platform_unsupported", "Processes")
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
async fn list(
    state: Inject<AppState>,
    Extension(caller): Extension<access::Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let owner = if q.target_type.is_none() && q.target_id.is_none() {
        None
    } else {
        if q.node.is_some() {
            return Err(ApiError::validation(
                "node",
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
        Some(owner.expect("validated"))
    };
    let after = match q.cursor.as_deref() {
        None => None,
        Some(c) => Some(
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("cursor", "invalid cursor"))?,
        ),
    };
    if let Some(owner) = &owner {
        owner_node(owner).await?;
    }
    let reader = access::process_reader(&state, &caller).await?;
    let (owner, node) = (owner.as_ref(), q.node.as_deref());
    let mut rows = pdb::list_readable(owner, node, reader, after, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|p| encode_cursor(&p.id.to_string()))
    } else {
        None
    };
    Ok(page(views(&state, rows).await?, next))
}

// ---- create ----

/// A checked process:create body.
struct CreateBody {
    owner: Owner,
    name: String,
    /// `systemd` or `docker`.
    runtime: &'static str,
    spec: Map<String, Value>,
    start: bool,
}

fn validate_create(body: Value) -> ApiResult<CreateBody> {
    let Value::Object(body) = body else {
        return Err(ApiError::validation(
            "body",
            "the request body must be a JSON object",
        ));
    };
    if let Some(k) = body.keys().find(|k| !BODY_KEYS.contains(&k.as_str())) {
        return Err(ApiError::validation(k, "is not a supported member"));
    }
    let mut e = Errors::default();
    let owner = parse_owner(&mut e, body.get("target_type"), body.get("target_id"));
    let name = body.get("name").and_then(Value::as_str);
    check_create_name(&mut e, name);
    match body.get("runtime").and_then(Value::as_str) {
        Some("systemd") => {}
        Some("docker") => return validate_docker_create(e, owner, name, &body),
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
        && !v.as_str().is_some_and(orbit_proto::is_canonical_path)
    {
        e.add("working_directory", CANONICAL_PATH);
    }
    if let Some(env) = body.get("environment") {
        check_environment(&mut e, env);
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
    if body
        .get("restart_on_deploy")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
    {
        e.add("restart_on_deploy", "must be true or false");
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
    if let Some(h) = body.get("health_check").filter(|v| !v.is_null()) {
        check_health_check(&mut e, "health_check", h);
    }
    let start = parse_start(&mut e, &body);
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
        runtime: "systemd",
        spec,
        start,
    })
}

fn check_create_name(errors: &mut Errors, name: Option<&str>) {
    if !name.is_some_and(valid_name) {
        errors.add(
            "name",
            "is required: 1 to 63 lowercase letters, digits or inner hyphens",
        );
    }
}

/// `start`: true when absent.
fn parse_start(e: &mut Errors, body: &Map<String, Value>) -> bool {
    match body.get("start") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            e.add("start", "must be true or false");
            false
        }
    }
}

/// process:create of a docker Process: on a node, with Orbit's docker members.
fn validate_docker_create(
    mut e: Errors,
    owner: Option<Owner>,
    name: Option<&str>,
    body: &Map<String, Value>,
) -> ApiResult<CreateBody> {
    if matches!(owner, Some(Owner::Instance(_))) {
        e.add(
            "target_type",
            "a docker Process runs on a node, not in an Instance",
        );
    }
    let mut spec: Map<String, Value> = docker::SPEC_KEYS
        .iter()
        .filter_map(|k| {
            body.get(*k)
                .filter(|v| !v.is_null())
                .map(|v| ((*k).to_owned(), v.clone()))
        })
        .collect();
    spec.insert(
        "egress".into(),
        body.get("egress").cloned().unwrap_or_else(|| json!([])),
    );
    // Members a docker Process does not take are refused, so the check sees them too.
    for key in docker::SYSTEMD_ONLY {
        if let Some(v) = body.get(*key) {
            spec.insert((*key).to_owned(), v.clone());
        }
    }
    docker::check(&mut e, &mut spec);
    let start = parse_start(&mut e, body);
    e.finish()?;
    Ok(CreateBody {
        owner: owner.expect("validated"),
        name: name.expect("validated").to_owned(),
        runtime: "docker",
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
    crate::api::SecretJson(StrictValue(body)): crate::api::SecretJson<StrictValue>,
) -> ApiResult<Response> {
    let tool = body.get("tool").cloned();
    let body = validate_create(body)?;
    Ok(accepted(create_operation(&state, body, tool).await?))
}

fn build_docker_spec(process: &orbit_extension::DockerProcess) -> ApiResult<Map<String, Value>> {
    let mut errors = Errors::default();
    if process.node.is_empty() {
        errors.add("target_id", "is required: the node name");
    }
    check_create_name(&mut errors, Some(&process.name));
    let environment: Map<String, Value> = process
        .environment
        .iter()
        .map(|(key, value)| (key.clone(), json!(value.expose())))
        .collect();
    let ports: Vec<_> = process
        .ports
        .iter()
        .map(|p| format!("{}:{}:{}", p.host, p.published, p.container))
        .collect();
    if let Some(startup) = &process.startup
        && (!startup.valid_files()
            || !startup.valid_healthcheck()
            || !startup.valid_check()
            || (startup.host_network && !ports.is_empty()))
    {
        return Err(ApiError::validation(
            "startup",
            "Invalid Docker startup configuration.",
        ));
    }
    // Use the existing encrypted Docker spec and its validation for both callers.
    let mut spec = Map::from_iter([
        ("image".into(), json!(process.image)),
        ("environment".into(), Value::Object(environment)),
        ("ports".into(), json!(ports)),
        ("volumes".into(), json!(process.volumes)),
    ]);
    if let Some(policy) = process.restart_policy {
        spec.insert("restart_policy".into(), json!(policy));
    }
    if let Some(check) = &process.health_check {
        spec.insert("health_check".into(), json!(check));
    }
    if let Some(startup) = &process.startup {
        spec.insert("startup".into(), json!(startup));
    } else {
        spec.insert("egress".into(), json!([]));
    }
    docker::check(&mut errors, &mut spec);
    errors.finish()?;
    Ok(spec)
}

/// Starts the same node-owned Docker Process as the HTTP API, using a typed request.
pub async fn create_docker(
    state: &AppState,
    process: orbit_extension::DockerProcess,
) -> ApiResult<db::Operation> {
    let spec = build_docker_spec(&process)?;
    let body = CreateBody {
        owner: Owner::Node(process.node),
        name: process.name,
        runtime: "docker",
        spec,
        start: process.start == orbit_extension::StartProcess::Running,
    };
    create_operation(state, body, None).await
}

async fn create_operation(
    state: &AppState,
    mut body: CreateBody,
    tool: Option<Value>,
) -> ApiResult<db::Operation> {
    let start = body.start;
    if let Owner::Instance(i) = body.owner {
        wait_for_instance(state, i).await?;
    }
    // The name check, the Process and its Operation are one transaction.
    let (p, op) = super::transaction(async move || {
        let node = owner_node(&body.owner).await?;
        if let Owner::Node(_) = body.owner {
            require_linux_node(&node).await?;
        }
        if let Owner::Instance(i) = body.owner {
            instance_free(i).await?;
            require_target_instance(i, TargetUse::Admission).await?;
            let app = operations::instances::application_of(i)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("instance {i} not found")))?;
            jobs::place_in_container(&mut body.spec, &app);
        }
        if pdb::find_by_name(&body.owner, &body.name).await?.is_some() {
            return Err(ApiError::conflict(
                "process.name_taken",
                "another Process of this owner already uses this name",
            ));
        }
        if let Owner::Instance(i) = body.owner {
            check_instance_port_conflict(i, None, &body.spec).await?;
        }
        if body.runtime == "docker" {
            require_docker_support(state, &node, &body.spec)?;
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
                runtime: body.runtime.into(),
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
        let tool = process_tool(&node, body.runtime, tool.as_ref()).await?;
        crate::db::tools::set_process_tool(p.id, tool).await?;
        let input = json!({
            "process": p.id, "name": p.name, "target_type": target_type,
            "target_id": target_id, "instance_id": instance_id, "start": body.start,
        });
        let op = operations::record(&node, kind::PROCESS_CREATE, input).await?;
        Ok((p, op))
    })
    .await?;
    operations::run(state, op.clone(), move |s| jobs::create(s, p.id, start));
    Ok(op)
}

// ---- update ----

/// The spec member that keeps the environment values an update replaced, so logs written before it stay redacted.
/// Secret like the environment: never shown, never sent to the agent.
const RETIRED: &str = "retired_secrets";

/// The most replaced values a Process keeps for redaction.
const RETIRED_MAX: usize = 100;

/// `new` with the environment values `old` held and `new` no longer does added to its retired values, newest last.
fn retire_secrets(old: &Map<String, Value>, mut new: Map<String, Value>) -> Map<String, Value> {
    let strings = |spec: &Map<String, Value>, key: &str| -> Vec<String> {
        match spec.get(key) {
            Some(Value::Object(m)) => m
                .values()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    };
    let current = strings(&new, "environment");
    let mut retired = strings(old, RETIRED);
    for v in strings(old, "environment") {
        if !current.contains(&v) && !retired.contains(&v) {
            retired.push(v);
        }
    }
    retired.retain(|v| !current.contains(v));
    let skip = retired.len().saturating_sub(RETIRED_MAX);
    retired.drain(..skip);
    if retired.is_empty() {
        new.remove(RETIRED);
    } else {
        new.insert(RETIRED.into(), json!(retired));
    }
    new
}

/// The values a Process's logs are redacted against: its environment, its Instance's `.env` values and the values
/// updates replaced.
fn log_secrets(p: &Process, instance: Option<&Map<String, Value>>) -> Vec<String> {
    let own = p.spec.get("environment").and_then(Value::as_object);
    let mut values = redact::values(own.into_iter().chain(instance));
    let retired = p
        .spec
        .get(RETIRED)
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for v in retired.filter_map(Value::as_str) {
        if v.len() >= 8 && !values.iter().any(|x| x == v) {
            values.push(v.to_owned());
        }
    }
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values
}

/// The fields that name a Process; process:update cannot change them (Orbit's `UpdateProcessRequest`).
const IDENTITY: &[&str] = &["target_type", "target_id", "name"];

/// Refuses `process:create` or `process:update` on Instance `instance_id` when the candidate spec
/// binds the container dev-server port (`5173`) already owned by a dev-server preset Process on
/// the same Instance (Orbit's `ContainerProcesses::devServer`, `409 process.container_port_conflict`).
async fn check_instance_port_conflict(
    instance_id: i64,
    except_id: Option<i64>,
    spec: &Map<String, Value>,
) -> ApiResult<()> {
    let existing =
        pdb::list_processes(&Owner::Instance(instance_id), None, usize::MAX >> 1).await?;
    for other in existing {
        if Some(other.id) == except_id {
            continue;
        }
        let port = crate::presets::CONTAINER_PORT;
        if crate::presets::preset_of(&other.spec).is_some()
            && crate::presets::uses_container_port(spec, port)
        {
            return Err(ApiError::conflict(
                "process.container_port_conflict",
                format!(
                    "port {port} conflicts with dev-server preset Process {}",
                    other.name
                ),
            ));
        }
    }
    Ok(())
}

/// The checked update of a systemd Process: its whole new spec, through process:create's rules. The stored
/// `environment_file` stays; the body cannot name one (Orbit's `UpdateProcessAction`). An Instance Process is then
/// placed in its container as on create (`application` is the Instance's application folder), so a cleared
/// `working_directory` falls back to that folder (Orbit's `ProcessSpecification`).
fn systemd_update(
    p: &Process,
    body: &Map<String, Value>,
    application: Option<&str>,
) -> ApiResult<Map<String, Value>> {
    if body.contains_key("egress") {
        return Err(ApiError::validation(
            "egress",
            "is allowed only for Docker Processes",
        ));
    }
    let mut merged = p.spec.clone();
    for (k, v) in body {
        if v.is_null() {
            merged.remove(k);
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    let mut full = merged.clone();
    full.retain(|k, _| BODY_KEYS.contains(&k.as_str()));
    full.insert("runtime".into(), json!("systemd"));
    full.insert("name".into(), json!(p.name));
    match p.instance_id {
        Some(i) => {
            full.insert("target_type".into(), json!("instance"));
            full.insert("target_id".into(), json!(i));
        }
        None => {
            full.insert("target_type".into(), json!("node"));
            full.insert("target_id".into(), json!(p.node));
        }
    }
    let checked = validate_create(Value::Object(full))?;
    let mut spec = checked.spec;
    if let Some(file) = p.spec.get("environment_file") {
        spec.insert("environment_file".into(), file.clone());
    }
    if let Some(app) = application {
        jobs::place_in_container(&mut spec, app);
    }
    Ok(spec)
}

/// The checked update of a docker Process: the stored spec with the given members replaced, checked whole.
fn docker_update(p: &Process, body: &Map<String, Value>) -> ApiResult<Map<String, Value>> {
    // The extension's pinned image is part of the trust boundary for host mounts and namespaces.
    if p.spec
        .get("startup")
        .and_then(|startup| startup.get("host_inspection"))
        .is_some_and(|inspection| !inspection.is_null())
    {
        return Err(ApiError::conflict(
            "process.extension_managed",
            "The owning extension manages this Process configuration.",
        ));
    }
    if body.contains_key("egress") && (body["egress"].is_null() || p.spec.contains_key("startup")) {
        return Err(ApiError::validation(
            "egress",
            "Provide a list for an ordinary Docker Process.",
        ));
    }
    if body.contains_key("command") && p.spec.contains_key("startup") {
        return Err(ApiError::validation(
            "command",
            "is not allowed: the owning extension sets this Process's command",
        ));
    }
    let mut spec = p.spec.clone();
    for (k, v) in body.iter().filter(|(k, _)| *k != "runtime" && *k != "tool") {
        if v.is_null() {
            spec.remove(k);
        } else {
            spec.insert(k.clone(), v.clone());
        }
    }
    let mut e = Errors::default();
    for k in body.keys() {
        if !docker::SPEC_KEYS.contains(&k.as_str())
            && !docker::SYSTEMD_ONLY.contains(&k.as_str())
            && k != "runtime"
            && k != "tool"
        {
            e.add(k, "is not supported for a docker Process");
        }
    }
    docker::check(&mut e, &mut spec);
    e.finish()?;
    Ok(spec)
}

/// process:update. A systemd Process gets its whole new unit (`process.create` converges it); a docker Process its new
/// container (`process.update`: pull, replace, check, switch back on failure). The desired state stays.
async fn update(
    state: Inject<AppState>,
    Path(raw): Path<String>,
    crate::api::SecretJson(StrictValue(body)): crate::api::SecretJson<StrictValue>,
) -> ApiResult<Response> {
    let Value::Object(body) = body else {
        return Err(ApiError::validation(
            "body",
            "the request body must be a JSON object",
        ));
    };
    let mut e = Errors::default();
    if body.is_empty() {
        e.add("body", "Provide at least one Process field to change.");
    }
    for field in IDENTITY {
        if body.contains_key(*field) {
            e.add(*field, "The Process identity cannot be changed.");
        }
    }
    if body.contains_key("start") {
        e.add(
            "start",
            "is not allowed: process:start and process:stop change the state",
        );
    }
    // systemd reads the file as root: a caller never names it (Orbit's `UpdateProcessAction`).
    if body.contains_key("environment_file") {
        e.add(
            "environment_file",
            "is not allowed: a Process keeps the environment file it was placed with",
        );
    }
    e.finish()?;
    Ok(accepted(
        update_operation(&state, process_id(&raw)?, body).await?,
    ))
}

/// Replaces the image of a Docker Process through normal Process update and rollback.
pub async fn update_docker_image(
    state: &AppState,
    id: i64,
    image: String,
) -> ApiResult<db::Operation> {
    let body = Map::from_iter([
        ("runtime".into(), json!("docker")),
        ("image".into(), json!(image)),
    ]);
    update_operation(state, id, body).await
}

/// The spec that [`reconcile_docker`] gives `held` for `process`. None when the node needs no order for it.
fn reconciled(
    held: &Process,
    process: &orbit_extension::DockerProcess,
    candidate: Map<String, Value>,
) -> ApiResult<Option<Map<String, Value>>> {
    if held.runtime != "docker"
        || held.instance_id.is_some()
        || held.node != process.node
        || held.name != process.name
    {
        return Err(ApiError::conflict(
            "process.invalid",
            "Expected a matching node-owned Docker Process.",
        ));
    }
    let spec = retire_secrets(&held.spec, candidate);
    let next = Process {
        spec: spec.clone(),
        ..held.clone()
    };
    Ok(jobs::contacts_node(held, &next).then_some(spec))
}

/// Whether [`reconcile_docker`] would start a container now: it replaces one that is to run, or makes that again.
pub async fn reconcile_starts(
    id: i64,
    process: &orbit_extension::DockerProcess,
) -> ApiResult<bool> {
    let candidate = build_docker_spec(process)?;
    let held = find(id).await?;
    Ok(held.desired_state == jobs::RUNNING && reconciled(&held, process, candidate)?.is_some())
}

/// Reconciles an existing node-owned Docker Process against the owning extension's typed spec.
/// Returns `Ok(None)` when the active Process already matches the desired agent spec.
pub async fn reconcile_docker(
    state: &AppState,
    id: i64,
    process: orbit_extension::DockerProcess,
) -> ApiResult<Option<db::Operation>> {
    let candidate_spec = build_docker_spec(&process)?;
    let held = find(id).await?;
    if jobs::busy(state, held.id) {
        return Err(busy());
    }
    let next = crate::api::transaction(async move || {
        let p = find(id).await?;
        let next = reconciled(&p, &process, candidate_spec)?;
        require_linux_node(&p.node).await?;
        let Some(spec) = next else {
            return Ok(None);
        };
        require_docker_support(state, &p.node, &spec)?;
        guard_process(&p, Some(&spec), false).await?;
        if jobs::busy(state, id) {
            return Err(busy());
        }
        let mut fields: Vec<&String> = spec.keys().filter(|k| *k != RETIRED).collect();
        fields.sort();
        let op = operations::record(
            &p.node,
            kind::PROCESS_UPDATE,
            json!({
                "process": p.id,
                "name": p.name,
                "instance_id": p.instance_id,
                "runtime": p.runtime,
                "fields": fields,
            }),
        )
        .await?;
        let payload = json!({"spec": spec});
        Ok(Some((p.id, op, payload)))
    })
    .await?;
    let Some((id, op, payload)) = next else {
        return Ok(None);
    };
    operations::run(state, op.clone(), move |s| jobs::update(s, payload, id));
    Ok(Some(op))
}

/// `409` when `node`'s agent cannot do all that is in the docker `spec` ([`jobs::docker_refusal`]): refused before anything is
/// recorded.
fn require_docker_support(
    state: &AppState,
    node: &str,
    spec: &Map<String, Value>,
) -> ApiResult<()> {
    match jobs::docker_refusal(state, node, spec) {
        Some((code, reason)) => Err(ApiError::conflict(code, reason)),
        None => Ok(()),
    }
}

async fn update_operation(
    state: &AppState,
    id: i64,
    body: Map<String, Value>,
) -> ApiResult<db::Operation> {
    let held = find(id).await?;
    if jobs::busy(state, held.id) {
        return Err(busy());
    }
    if let Some(i) = held.instance_id {
        wait_for_instance(state, i).await?;
    }
    let (id, op, payload) = crate::api::transaction(async || {
        let p = find(id).await?;
        match p.instance_id {
            Some(i) => {
                instance_free(i).await?;
                require_target_instance(i, TargetUse::Admission).await?;
            }
            None => require_linux_node(&p.node).await?,
        }
        // Ported from Orbit's UpdateProcessAction::record (line 74-76): preset Processes keep
        // their preset command and routing identity and cannot be modified through process:update.
        if p.spec.get("preset").is_some_and(|v| !v.is_null()) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.option_invalid",
                "Preset Processes cannot be updated.",
            ));
        }
        if let Some(r) = body.get("runtime")
            && r.as_str() != Some(p.runtime.as_str())
        {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "process.target_unsupported",
                "a Process keeps its runtime; destroy it and create one with the other runtime",
            ));
        }
        // As process:create: the Tool a systemd Process runs; null clears it. Applied only when the
        // agent confirms the update.
        let tool = if body.contains_key("tool") {
            Some(process_tool(&p.node, &p.runtime, body.get("tool")).await?)
        } else {
            None
        };
        let application = match p.instance_id {
            Some(i) if p.runtime != "docker" => Some(
                operations::instances::application_of(i)
                    .await?
                    .ok_or_else(|| ApiError::not_found(format!("instance {i} not found")))?,
            ),
            _ => None,
        };
        let spec = retire_secrets(
            &p.spec,
            match p.runtime.as_str() {
                "docker" => docker_update(&p, &body)?,
                _ => systemd_update(&p, &body, application.as_deref())?,
            },
        );
        guard_process(&p, Some(&spec), false).await?;
        if p.runtime == "docker" {
            let candidate = Process {
                spec: spec.clone(),
                ..p.clone()
            };
            if jobs::contacts_node(&p, &candidate) {
                require_docker_support(state, &p.node, &spec)?;
            }
        }
        if let Some(i) = p.instance_id {
            check_instance_port_conflict(i, Some(p.id), &spec).await?;
        }
        if jobs::busy(state, id) {
            return Err(busy());
        }
        let mut fields: Vec<&String> = body.keys().collect();
        fields.sort();
        let op = operations::record(
            &p.node,
            kind::PROCESS_UPDATE,
            json!({"process": p.id, "name": p.name, "instance_id": p.instance_id,
                   "runtime": p.runtime, "fields": fields}),
        )
        .await?;
        // The candidate spec (which holds environment secrets) and any Tool change live only in the
        // Operation's task until the agent confirms the update, so a rollback or failure never
        // leaves the Process record with an unapplied spec.
        let mut payload = json!({"spec": spec});
        if let Some(tool) = tool {
            payload["tool"] = json!(tool);
        }
        Ok((p.id, op, payload))
    })
    .await?;
    operations::run(state, op.clone(), move |s| jobs::update(s, payload, id));
    Ok(op)
}

/// Environment rules shared by create and update: at most 100 valid names with one-line values.
fn check_environment(e: &mut Errors, env: &Value) {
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

// ---- start, stop, restart, destroy ----

/// Checks the Process is free and records its Operation under one lock. Another change of the same Process refuses at
/// once; an Instance's Process first waits for the other changes of its Instance ([`wait_for_instance`]).
async fn begin(
    state: &AppState,
    raw: &str,
    kind: &str,
    use_: TargetUse,
    check: impl FnOnce(&Process) -> ApiResult<()>,
) -> ApiResult<(Process, db::Operation)> {
    let id = process_id(raw)?;
    let p = find(id).await?;
    check(&p)?;
    if jobs::busy(state, id) {
        return Err(busy());
    }
    if let Some(i) = p.instance_id {
        wait_for_instance(state, i).await?;
    }
    crate::api::transaction(async move || {
        let p = find(id).await?;
        if jobs::busy(state, id) {
            return Err(busy());
        }
        if let Some(i) = p.instance_id {
            instance_free(i).await?;
            require_target_instance(i, use_).await?;
        }
        if matches!(kind, kind::PROCESS_STOP | kind::PROCESS_DESTROY) {
            guard_process(&p, None, kind == kind::PROCESS_DESTROY).await?;
        }
        let op = operations::record(
            &p.node,
            kind,
            json!({"process": p.id, "name": p.name, "instance_id": p.instance_id}),
        )
        .await?;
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
    let (p, op) = begin(&state, &raw, kind, TargetUse::Admission, |_| Ok(())).await?;
    operations::run(&state, op.clone(), move |s| jobs::control(s, p.id, agent));
    Ok(accepted(op))
}

pub async fn control_docker(
    state: &AppState,
    id: i64,
    target: orbit_extension::StartProcess,
) -> ApiResult<db::Operation> {
    let (kind, action) = if target == orbit_extension::StartProcess::Running {
        (kind::PROCESS_START, action::PROCESS_START)
    } else {
        (kind::PROCESS_STOP, action::PROCESS_STOP)
    };
    let (process, operation) = begin(state, &id.to_string(), kind, TargetUse::Admission, |p| {
        if p.runtime == "docker" && p.instance_id.is_none() {
            Ok(())
        } else {
            Err(ApiError::conflict(
                "process.invalid",
                "Expected a node-owned Docker Process.",
            ))
        }
    })
    .await?;
    operations::run(state, operation.clone(), move |s| {
        jobs::control(s, process.id, action)
    });
    Ok(operation)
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
    let confirm = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        let v: Value = serde_json::from_slice(&body)
            .map_err(|e| ApiError::validation("body", e.to_string()))?;
        let Value::Object(mut v) = v else {
            return Err(ApiError::validation("body", "must be a JSON object"));
        };
        if v.keys().any(|k| k != "instance_id") {
            return Err(ApiError::validation(
                "body",
                "only instance_id is supported",
            ));
        }
        match v.remove("instance_id") {
            None | Some(Value::Null) => None,
            Some(i) => Some(i.as_i64().filter(|i| *i > 0).ok_or_else(|| {
                ApiError::validation("instance_id", "must be a positive integer")
            })?),
        }
    };
    Ok(accepted(destroy_operation(&state, &raw, confirm).await?))
}

pub async fn destroy_operation(
    state: &AppState,
    raw: &str,
    confirm: Option<i64>,
) -> ApiResult<db::Operation> {
    let (p, op) = begin(
        state,
        raw,
        kind::PROCESS_DESTROY,
        TargetUse::Inspection,
        |p| match (p.instance_id, confirm) {
            (Some(_), None) => Err(ApiError::validation(
                "instance_id",
                "is required to destroy an Instance's Process",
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
        },
    )
    .await?;
    operations::run(state, op.clone(), move |s| jobs::destroy(s, p.id));
    Ok(op)
}

// ---- logs ----

#[derive(Deserialize)]
struct LogsQuery {
    lines: Option<u32>,
    follow: Option<bool>,
}

/// The unit's newest journal entries, newest first, with the Process's environment values redacted. Starts no
/// Operation. With `follow=true` the response streams the newest lines and then every new one, one JSON frame per line,
/// until the client closes it.
async fn logs(
    state: Inject<AppState>,
    Path(raw): Path<String>,
    query: Result<Query<LogsQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let Query(q) = query?;
    let lines = q.lines.unwrap_or(DEFAULT_LOG_LINES);
    if !(1..=MAX_LOG_LINES).contains(&lines) {
        return Err(ApiError::validation("lines", "must be between 1 and 1000"));
    }
    let id = process_id(&raw)?;
    let p = find(id).await?;
    let at = jobs::placement(&p)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    if at == jobs::Placement::Pending {
        return Err(ApiError::conflict(
            "process.target_unavailable",
            format!(
                "process {} waits for its production Instance's first release",
                p.id
            ),
        ));
    }
    if let Some(i) = p.instance_id {
        require_target_instance(i, TargetUse::Inspection).await?;
    }
    super::require_named_node_online(&state, &p.node, "node.unavailable").await?;
    let instance = match p.instance_id {
        Some(id) => db::instances::get(id).await?.map(|i| i.environment),
        None => None,
    };
    let values = log_secrets(&p, instance.as_ref());
    if q.follow == Some(true) {
        let source = if p.runtime == "docker" {
            json!({"type": "docker", "process_id": p.id, "name": p.name})
        } else {
            json!({
                "type": "process", "process_id": p.id, "name": p.name,
                "instance_id": p.instance_id, "production": at == jobs::Placement::Live,
            })
        };
        return crate::logs::follow(
            &state,
            &p.node,
            source,
            lines,
            values,
            "process.logs_failed",
        )
        .await;
    }
    let call = orbit_proto::rpc::ProcessLogs {
        process_id: p.id.unsigned_abs(),
        name: p.name.clone(),
        instance_id: p.instance_id.map(i64::unsigned_abs),
        production: at == jobs::Placement::Live,
        runtime: if p.runtime == "docker" {
            orbit_proto::rpc::ProcessRuntime::Docker
        } else {
            orbit_proto::rpc::ProcessRuntime::Systemd
        },
        lines,
    };
    let out = operations::call(&state, &p.node, &call)
        .await
        .map_err(|m| {
            if m.starts_with("process.target_inactive") {
                ApiError::conflict("process.target_inactive", m)
            } else {
                ApiError::new(StatusCode::BAD_GATEWAY, "process.logs_failed", m)
            }
        })?;
    let text = redact::log_text(&out.output, &values);
    Ok(data(json!({"id": p.id, "name": p.name, "lines": lines, "logs": text})).into_response())
}

/// The Tool a Process names with `tool`: its id, or its package on the Process's node. `null` or absent names none. Only a
/// systemd Process runs a Tool: a docker Process upgrades through its image. The agent Tool restarts its own unit.
pub async fn process_tool(
    node: &str,
    runtime: &str,
    raw: Option<&Value>,
) -> ApiResult<Option<i64>> {
    let field = |m: String| ApiError::validation("tool", m);
    let tool = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(_) if runtime != "systemd" => {
            return Err(field(
                "only a systemd Process runs a Tool; a docker Process upgrades through its image"
                    .into(),
            ));
        }
        Some(Value::Number(n)) => {
            let id = n
                .as_i64()
                .filter(|id| *id > 0)
                .ok_or_else(|| field("must be a Tool id or package".into()))?;
            crate::db::tools::get(id)
                .await?
                .ok_or_else(|| field(format!("tool {id} not found")))?
        }
        Some(Value::String(package)) if crate::validation::process::valid_package(package) => {
            let mut found: Vec<_> = crate::db::tools::list(node)
                .await?
                .into_iter()
                .filter(|t| t.package == *package)
                .collect();
            match found.len() {
                0 => return Err(field(format!("node {node} has no Tool {package}"))),
                1 => found.remove(0),
                _ => {
                    return Err(field(format!(
                        "node {node} has more than one Tool {package}; name it by id"
                    )));
                }
            }
        }
        Some(_) => return Err(field("must be a Tool id or package".into())),
    };
    if tool.node != node {
        return Err(field(format!(
            "tool {} is on node {}, not on the Process's node {node}",
            tool.id, tool.node
        )));
    }
    if tool.is_core() {
        return Err(field("the agent Tool restarts its own unit".into()));
    }
    if tool.is_removing() {
        return Err(field(format!("tool {} is being removed", tool.id)));
    }
    Ok(Some(tool.id))
}

/// The container ports that answer on `address:port` under `spec`.
fn serving(
    spec: &Map<String, Value>,
    (address, port): (std::net::Ipv4Addr, u16),
) -> std::collections::BTreeSet<u16> {
    docker::bindings(spec)
        .filter(|b| b.host_port == port && (b.host_ip == address || b.host_ip.is_unspecified()))
        .map(|b| b.container_port)
        .collect()
}

/// Refuses a change that takes a Node service away from an attached Instance. An update (`candidate`) must keep
/// serving each attached endpoint from the same container ports; one the stored spec does not serve has nothing to
/// lose. Stop and destroy (no `candidate`) refuse while any attachment exists.
pub async fn guard_process(
    process: &Process,
    candidate: Option<&Map<String, Value>>,
    destroy: bool,
) -> ApiResult<()> {
    let endpoints = crate::db::node_services::endpoints(process.id).await?;
    let withdrawn = endpoints.into_iter().any(|endpoint| {
        candidate.is_none_or(|candidate| {
            let stored = serving(&process.spec, endpoint);
            !stored.is_empty() && stored != serving(candidate, endpoint)
        })
    });
    if !withdrawn {
        return Ok(());
    }
    let code = if destroy {
        "process.required_by_instance_node_service"
    } else {
        "process.node_service_endpoint_in_use"
    };
    Err(ApiError::conflict(
        code,
        "Detach the dependent Instance Node services before withdrawing their TCP publication.",
    ))
}

#[cfg(test)]
#[path = "processes_tests.rs"]
mod tests;

#[cfg(test)]
mod retired_tests {
    use super::*;

    #[test]
    fn replaced_values_stay_redacted_until_they_return() {
        let spec = |env: Value, retired: Option<Value>| {
            let mut m = Map::from_iter([("environment".to_owned(), env)]);
            if let Some(r) = retired {
                m.insert(RETIRED.into(), r);
            }
            m
        };
        let old = spec(
            json!({"A": "first-secret", "B": "kept-value"}),
            Some(json!(["older-secret"])),
        );
        let new = retire_secrets(
            &old,
            spec(json!({"A": "second-secret", "B": "kept-value"}), None),
        );
        assert_eq!(new[RETIRED], json!(["older-secret", "first-secret"]));
        // A value that comes back is current again, not retired.
        let back = retire_secrets(&new, spec(json!({"A": "older-secret"}), None));
        assert_eq!(
            back[RETIRED],
            json!(["first-secret", "second-secret", "kept-value"])
        );
        let mut p = crate::db::processes::Process {
            id: 1,
            node: "n".into(),
            instance_id: None,
            project_process_id: None,
            project_copy: false,
            name: "a".into(),
            runtime: "systemd".into(),
            spec: back,
            desired_state: "running".into(),
            status: "active".into(),
            runtime_status: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let values = log_secrets(&p, None);
        for v in [
            "older-secret",
            "first-secret",
            "second-secret",
            "kept-value",
        ] {
            assert!(values.iter().any(|x| x == v), "{v}");
        }
        p.spec = retire_secrets(&Map::new(), spec(json!({}), None));
        assert!(!p.spec.contains_key(RETIRED));
    }
}
